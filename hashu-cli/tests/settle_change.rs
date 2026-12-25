//! A redemption that settles early returns the undelivered TiH as change.
//!
//! Runs a real cdk mint over HTTP with the `hashrate` melt and a fake
//! Lightning rail, and a stock cdk wallet against it. The wallet buys TiH,
//! redeems all of it, and the ledger is credited part of the way before the
//! redemption is settled. The wallet's own melt flow sends the blank outputs
//! (the quote puts the refundable part in the fee reserve) and unblinds the
//! change the mint signs on them.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cdk::amount::SplitTarget;
use cdk::mint::{MintBuilder, MintMeltLimits, UnitConfig};
use cdk::mint_url::MintUrl;
use cdk::nuts::nut00::PreMintSecrets;
use cdk::nuts::nut00::{KnownMethod, ProofsMethods};
use cdk::nuts::Token;
use cdk::nuts::{CurrencyUnit, MeltQuoteState, PaymentMethod};
use cdk::wallet::{MeltOutcome, ReceiveOptions, Wallet};
use cdk::Amount;
use cdk_fake_wallet::FakeWallet;
use hashu_cli::checkout::CheckoutState;
use hashu_cli::operator::MintControls;
use hashu_cli::orders::OrderBook;
use hashu_core::hashprice::{HashpriceOracle, HashpriceSample, SampleBuffer};
use hashu_core::redemption::{RedemptionLedger, RedemptionState, HASHES_PER_TIH};
use hashu_mint::lightning::{add_lightning_issuance, lightning_issuer};
use hashu_mint::melt::{redemption_id_for, HashrateMelter, METHOD as HASHRATE};
use hashu_mint::payment::tih_unit;
use hashu_mint::pricing::MsatPerPihFromHashprice;
use hashu_proxy::meter::HashrateMeter;
use hashu_proxy::ProxyMetrics;

#[derive(Debug)]
struct FixedOracle(SampleBuffer);

impl HashpriceOracle for FixedOracle {
    fn sample_at(&self, t: SystemTime) -> Option<f64> {
        self.0.sample_at(t)
    }
    fn latest(&self) -> Option<HashpriceSample> {
        self.0.latest()
    }
}

struct Harness {
    ledger: Arc<RedemptionLedger>,
    wallet: Wallet,
    mint: Arc<cdk::mint::Mint>,
    url: String,
    _server: tokio::task::JoinHandle<()>,
}

/// Mint on an ephemeral port, and a wallet holding `tih` TiH from it.
/// A stock cdk wallet at `url` holding `tih` freshly bought TiH.
async fn funded_wallet(url: &str, tih: u64) -> Wallet {
    let wallet = Wallet::new(
        url,
        CurrencyUnit::Custom("tih".into()),
        Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap()),
        std::array::from_fn(|_| rand::random()),
        None,
    )
    .unwrap();
    let quote = wallet
        .mint_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(Amount::from(tih)),
            None,
            None,
        )
        .await
        .unwrap();
    // The fake node marks the invoice paid on its own, shortly after.
    // Allow up to 30 s: a coverage-instrumented build running the tests in
    // parallel on a CI runner can take well over the usual few hundred ms.
    let mut minted = None;
    for _ in 0..300 {
        // Ask the mint to check the node first, as the checkout page does:
        // the fake node can report the payment before the mint has stored
        // the quote, and then only a check finds it.
        let _ = wallet.check_mint_quote_status(&quote.id).await;
        if let Ok(p) = wallet.mint(&quote.id, SplitTarget::default(), None).await {
            minted = Some(p);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(minted.is_some(), "mint quote never paid");
    assert_eq!(u64::from(wallet.total_balance().await.unwrap()), tih);
    wallet
}

async fn harness(tih: u64) -> Harness {
    let ledger = Arc::new(RedemptionLedger::new());
    let mut b = MintBuilder::new(Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()));
    b.configure_unit(
        tih_unit(),
        UnitConfig {
            amounts: (0..11).map(|i| 1u64 << i).collect(),
            input_fee_ppk: 0,
        },
    )
    .unwrap();
    b.add_payment_processor(
        tih_unit(),
        PaymentMethod::Custom(HASHRATE.into()),
        MintMeltLimits::new(1, 1000),
        Arc::new(
            HashrateMelter::new(ledger.clone())
                .with_min_tih(1)
                .with_max_tih(1000),
        ),
    )
    .await
    .unwrap();
    let mut prices = SampleBuffer::new(4, Duration::from_secs(3600));
    prices.push(HashpriceSample::from_sats_per_th_per_day(
        SystemTime::now(),
        48.0,
    ));
    let pricer = MsatPerPihFromHashprice::new(Arc::new(FixedOracle(prices)));
    let node = Arc::new(FakeWallet::new(
        cdk::types::FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 0.0,
        },
        HashMap::new(),
        HashSet::new(),
        0,
        CurrencyUnit::Sat,
    ));
    let b = add_lightning_issuance(
        b,
        lightning_issuer(pricer, node),
        MintMeltLimits::new(1, 1000),
    )
    .await
    .unwrap();
    let keystore = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let mint = Arc::new(
        b.build_with_seed(keystore, &rand::random::<[u8; 32]>())
            .await
            .unwrap(),
    );
    mint.start().await.unwrap();

    let app = cdk_axum::create_mint_router(mint.clone(), vec![HASHRATE.to_string()])
        .await
        .unwrap()
        .layer(axum::middleware::from_fn_with_state(
            mint.clone(),
            hashu_cli::melt_change::fill,
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let wallet = funded_wallet(&url, tih).await;

    Harness {
        ledger,
        wallet,
        mint,
        url,
        _server: server,
    }
}

/// Melt everything the wallet holds with the `hashrate` method. Returns
/// the melt quote id and the redemption id.
async fn redeem_all(
    h: &Harness,
    amount_tih: u64,
) -> (String, hashu_core::redemption::RedemptionId) {
    redeem_all_with(h, amount_tih, None).await
}

/// [`redeem_all`] with a `stop_hash` in the melt request, as the Hashu
/// wallet sends it.
async fn redeem_all_with(
    h: &Harness,
    amount_tih: u64,
    stop_hash: Option<String>,
) -> (String, hashu_core::redemption::RedemptionId) {
    let mut request = serde_json::json!({
        "pool_url": "stratum+tcp://pool.example:3333",
        "worker_name": "bob.rig1",
        "amount_tih": amount_tih,
    });
    if let Some(sh) = stop_hash {
        request["stop_hash"] = sh.into();
    }
    let request = request.to_string();
    let rid = redemption_id_for(&request);
    let quote = h
        .wallet
        .melt_quote(PaymentMethod::Custom(HASHRATE.into()), request, None, None)
        .await
        .unwrap();
    // The floor is the quote amount; the rest is the refundable reserve.
    assert_eq!(u64::from(quote.amount), 1);
    assert_eq!(u64::from(quote.fee_reserve), amount_tih - 1);
    let prepared = h
        .wallet
        .prepare_melt(&quote.id, HashMap::new())
        .await
        .unwrap();
    match prepared.confirm_prefer_async().await.unwrap() {
        MeltOutcome::Pending(_) => {}
        MeltOutcome::Paid(_) => panic!("a redemption can't be paid at once"),
    }
    assert_eq!(u64::from(h.wallet.total_balance().await.unwrap()), 0);
    // An async melt runs the backend in the background, so the redemption
    // can open just after the wallet's call returns.
    assert_eq!(opened(&h.ledger, &rid).await.floor_tih, 1);
    (quote.id, rid)
}

/// The redemption `rid`, once the mint has opened it.
async fn opened(
    ledger: &RedemptionLedger,
    rid: &hashu_core::redemption::RedemptionId,
) -> hashu_core::redemption::Redemption {
    for _ in 0..100 {
        if let Some(r) = ledger.get(rid) {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("redemption {rid} never opened")
}

/// The wallet's view of the melt after checking with the mint. cdk 0.16
/// finalizes a pending melt during the check but answers with the state it
/// read before, so the first check after completion still says pending and
/// the wallet picks up the result on the next one (real wallets poll).
async fn paid_state(h: &Harness, quote_id: &str) -> MeltQuoteState {
    let mut state = MeltQuoteState::Unknown;
    for _ in 0..3 {
        state = h
            .wallet
            .check_melt_quote_status(quote_id)
            .await
            .unwrap()
            .state;
        if state == MeltQuoteState::Paid {
            break;
        }
    }
    state
}

#[tokio::test(flavor = "multi_thread")]
async fn settled_redemption_returns_undelivered_tih_as_change() {
    let h = harness(10).await;
    let (quote_id, rid) = redeem_all(&h, 10).await;

    // 3.5 TiH delivered, then the miner drops off.
    let half_share = (HASHES_PER_TIH * 7 / 2) as f64 / (1u64 << 32) as f64;
    h.ledger.credit_share(&rid, half_share).unwrap();
    assert_ne!(paid_state(&h, &quote_id).await, MeltQuoteState::Paid);
    assert_eq!(u64::from(h.wallet.total_balance().await.unwrap()), 0);

    let s = h.ledger.settle(&rid).unwrap();
    assert_eq!((s.spent_tih, s.change_tih), (4, 6));

    assert_eq!(paid_state(&h, &quote_id).await, MeltQuoteState::Paid);
    assert_eq!(h.ledger.get(&rid).unwrap().state, RedemptionState::Settled);
    // The wallet unblinded the change from its own blanks: 6 fresh TiH.
    assert_eq!(u64::from(h.wallet.total_balance().await.unwrap()), 6);
    let proofs = h.wallet.get_unspent_proofs().await.unwrap();
    let mut amounts: Vec<u64> = proofs.iter().map(|p| u64::from(p.amount)).collect();
    amounts.sort();
    assert_eq!(amounts, vec![2, 4], "change in power-of-two denominations");
}

#[tokio::test(flavor = "multi_thread")]
async fn completed_redemption_returns_no_change() {
    let h = harness(5).await;
    let (quote_id, rid) = redeem_all(&h, 5).await;
    h.ledger.credit_share(&rid, 1e7).unwrap(); // ~4.3e16 hashes > 5 TiH
    assert!(h.ledger.get(&rid).unwrap().is_complete());
    assert_eq!(paid_state(&h, &quote_id).await, MeltQuoteState::Paid);
    assert_eq!(u64::from(h.wallet.total_balance().await.unwrap()), 0);
}

/// A wallet that lost track of its redemption never checks the quote
/// again. The melter reports payment success the moment the redemption
/// ends, so cdk finalizes the melt with nobody checking: inputs spent (not
/// stuck pending) and change signed.
#[tokio::test(flavor = "multi_thread")]
async fn an_ended_redemption_finalizes_its_melt_unchecked() {
    let h = harness(10).await;
    let (quote_id, rid) = redeem_all(&h, 10).await;
    let stored = || {
        let mint = h.mint.clone();
        let id = quote_id.clone();
        async move {
            mint.melt_quotes()
                .await
                .unwrap()
                .into_iter()
                .find(|q| q.id.to_string() == id)
                .unwrap()
                .state
        }
    };
    // Still running: stays pending.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(stored().await, MeltQuoteState::Pending);

    h.ledger.settle(&rid).unwrap();
    // Wait for the payment event to land: no quote check involved.
    let mut state = stored().await;
    for _ in 0..200 {
        if state == MeltQuoteState::Paid {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        state = stored().await;
    }
    assert_eq!(state, MeltQuoteState::Paid);

    // The wallet comes back later: its change is there.
    assert_eq!(paid_state(&h, &quote_id).await, MeltQuoteState::Paid);
    assert_eq!(u64::from(h.wallet.total_balance().await.unwrap()), 9);
}

/// Same for a redemption that completes by shares rather than a settle.
#[tokio::test(flavor = "multi_thread")]
async fn a_completed_redemption_finalizes_its_melt_unchecked() {
    let h = harness(5).await;
    let (quote_id, rid) = redeem_all(&h, 5).await;
    h.ledger.credit_share(&rid, 1e7).unwrap();
    for _ in 0..200 {
        let q = h.mint.melt_quotes().await.unwrap();
        if q.iter()
            .any(|q| q.id.to_string() == quote_id && q.state == MeltQuoteState::Paid)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("melt quote never finalized");
}

/// Serve the buyer checkout against the harness mint, with `orders`.
async fn serve_checkout(h: &Harness, orders: Arc<OrderBook>) -> String {
    serve_checkout_min(h, orders, 1).await
}

/// [`serve_checkout`] with a smallest redemption of `min_redeem_tih`.
async fn serve_checkout_min(h: &Harness, orders: Arc<OrderBook>, min_redeem_tih: u64) -> String {
    let ledger = h.ledger.clone();
    let meter = Arc::new(HashrateMeter::new(
        Arc::new(ProxyMetrics::default()),
        ledger.clone(),
        Duration::from_secs(60),
    ));
    let state = Arc::new(CheckoutState::new(
        h.url.clone(),
        h.url.clone(),
        Arc::new(MintControls::new(0)),
        None,
        None,
        vec!["bolt11".into()],
        min_redeem_tih,
        1000,
        ledger,
        h.mint.clone(),
        meter,
        orders,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = hashu_cli::checkout::router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn get_json(url: &str) -> serde_json::Value {
    let r = reqwest::get(url).await.unwrap();
    assert!(r.status().is_success(), "{url}: {}", r.status());
    r.json().await.unwrap()
}

/// The redeemer's whole token as a cashuB string.
async fn token_of(h: &Harness) -> String {
    let proofs = h.wallet.get_unspent_proofs().await.unwrap();
    Token::new(
        MintUrl::from_str(&h.url).unwrap(),
        proofs,
        None,
        CurrencyUnit::Custom("tih".into()),
    )
    .to_string()
}

async fn post_json(url: &str, body: serde_json::Value) -> serde_json::Value {
    let r = reqwest::Client::new()
        .post(url)
        .json(&body)
        .send()
        .await
        .unwrap();
    let ok = r.status().is_success();
    let v: serde_json::Value = r.json().await.unwrap();
    assert!(ok, "{url}: {v}");
    v
}

/// The checkout page's flow, with the browser played by this test: it
/// makes the blank outputs, the server melts the token with them, and once
/// the redemption settles the "browser" restores and unblinds the change
/// itself. The server never holds anything that can spend it.
#[tokio::test(flavor = "multi_thread")]
async fn checkout_order_change_is_unblinded_by_the_redeemer() {
    let h = harness(10).await;
    let dir = tempfile::tempdir().unwrap();
    let orders_path = dir.path().join("redemption-orders.json");
    let checkout = serve_checkout(&h, Arc::new(OrderBook::persistent(&orders_path).unwrap())).await;

    // The browser's blanks: 4 cover change below 16 TiH.
    let keyset = h
        .mint
        .keysets()
        .keysets
        .into_iter()
        .find(|k| k.unit == tih_unit() && k.active)
        .unwrap();
    let blanks = PreMintSecrets::blank(keyset.id, Amount::from(10)).unwrap();
    assert_eq!(blanks.blinded_messages().len(), 4);

    let r = post_json(
        &format!("{checkout}/checkout/api/redeem"),
        serde_json::json!({
            "token": token_of(&h).await,
            "pool_url": "stratum+tcp://pool.example:3333",
            "worker_name": "bob.rig1",
            "outputs": blanks.blinded_messages(),
        }),
    )
    .await;
    let order_id = r["order_id"].as_str().expect("order id").to_string();
    assert_eq!(r["order_path"], format!("/checkout/order/{order_id}"));
    let rid: hashu_core::redemption::RedemptionId =
        r["redemption_id"].as_str().unwrap().parse().unwrap();
    // The token was melted as it was: the redeemer's wallet no longer
    // counts it as spendable, and nothing passed through a server wallet.
    let state = h
        .mint
        .check_state(&cdk::nuts::CheckStateRequest {
            ys: h.wallet.get_unspent_proofs().await.unwrap().ys().unwrap(),
        })
        .await
        .unwrap();
    assert!(state
        .states
        .iter()
        .all(|s| s.state != cdk::nuts::State::Unspent));

    let page = reqwest::get(format!("{checkout}/checkout/order/{order_id}"))
        .await
        .unwrap();
    assert!(page.status().is_success());
    let js = reqwest::get(format!("{checkout}/checkout/change.js"))
        .await
        .unwrap();
    assert!(js.status().is_success());
    let order_api = format!("{checkout}/checkout/api/order/{order_id}");
    let o = get_json(&order_api).await;
    assert!(
        ["opening", "pending"].contains(&o["state"].as_str().unwrap()),
        "{o}"
    );
    assert_eq!(o["change"]["state"], "open");
    let missing = reqwest::get(format!(
        "{checkout}/checkout/api/order/{}",
        hashu_cli::orders::new_order_id()
    ))
    .await
    .unwrap();
    assert_eq!(missing.status(), 404);

    // 3.5 TiH delivered, then settled: 6 TiH of change, signed on our blanks.
    opened(&h.ledger, &rid).await;
    let share = (HASHES_PER_TIH * 7 / 2) as f64 / (1u64 << 32) as f64;
    h.ledger.credit_share(&rid, share).unwrap();
    h.ledger.settle(&rid).unwrap();
    let o = get_json(&order_api).await;
    assert_eq!(o["state"], "settled");
    assert_eq!(o["change"]["state"], "ready", "{o}");
    assert_eq!(o["change"]["tih"], 6);
    assert_eq!(o["change"]["mint_url"], h.url);
    // The server reports, it doesn't hold: no token, and nothing secret on disk.
    assert!(o["change"].get("token").is_none());
    let saved = std::fs::read_to_string(&orders_path).unwrap();
    assert!(
        !saved.contains("seed") && !saved.contains("token"),
        "{saved}"
    );

    // The "browser" restores the signatures on its blanks over the mint's
    // public API (NUT-09) and unblinds them.
    let restored: cdk::nuts::RestoreResponse = serde_json::from_value(
        post_json(
            &format!("{}/v1/restore", h.url),
            serde_json::json!({ "outputs": blanks.blinded_messages() }),
        )
        .await,
    )
    .unwrap();
    let mut rs = Vec::new();
    let mut secrets = Vec::new();
    for out in &restored.outputs {
        let p = blanks
            .iter()
            .find(|p| p.blinded_message.blinded_secret == out.blinded_secret)
            .unwrap();
        rs.push(p.r.clone());
        secrets.push(p.secret.clone());
    }
    let keys = h.mint.keyset_pubkeys(&keyset.id).unwrap().keysets[0]
        .keys
        .clone();
    let proofs = cdk::dhke::construct_proofs(restored.signatures, rs, secrets, &keys).unwrap();
    let mut amounts: Vec<u64> = proofs.iter().map(|p| u64::from(p.amount)).collect();
    amounts.sort();
    assert_eq!(amounts, vec![2, 4]);

    // A restart (same orders file) still reports the change as ready.
    let restarted =
        serve_checkout(&h, Arc::new(OrderBook::persistent(&orders_path).unwrap())).await;
    let again = get_json(&format!("{restarted}/checkout/api/order/{order_id}")).await;
    assert_eq!(again["change"]["state"], "ready");

    // The change is real TiH: another wallet can receive it.
    let change = Token::new(
        MintUrl::from_str(&h.url).unwrap(),
        proofs,
        None,
        CurrencyUnit::Custom("tih".into()),
    )
    .to_string();
    let other = Wallet::new(
        &h.url,
        CurrencyUnit::Custom("tih".into()),
        Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap()),
        [5u8; 64],
        None,
    )
    .unwrap();
    let got = other
        .receive(&change, ReceiveOptions::default())
        .await
        .unwrap();
    assert_eq!(u64::from(got), 6);
}

/// Without blank outputs (an API client that sent none), an early settle
/// has nowhere to sign the change: the order says so.
#[tokio::test(flavor = "multi_thread")]
async fn order_without_blanks_reports_unclaimable_change() {
    let h = harness(4).await;
    let checkout = serve_checkout(&h, Arc::new(OrderBook::new())).await;
    let r = post_json(
        &format!("{checkout}/checkout/api/redeem"),
        serde_json::json!({
            "token": token_of(&h).await,
            "pool_url": "stratum+tcp://pool.example:3333",
            "worker_name": "bob.rig1",
        }),
    )
    .await;
    let rid: hashu_core::redemption::RedemptionId =
        r["redemption_id"].as_str().unwrap().parse().unwrap();
    opened(&h.ledger, &rid).await;
    h.ledger.settle(&rid).unwrap();
    let o = get_json(&format!(
        "{checkout}/checkout/api/order/{}",
        r["order_id"].as_str().unwrap()
    ))
    .await;
    assert_eq!(o["change"]["state"], "unclaimable", "{o}");
    assert_eq!(o["change"]["tih"], 3);
}

/// A token pays for hashrate once. Below the smallest redemption nothing is
/// spent; a second redemption of the same token is refused (pending while
/// the first runs, spent after) and opens nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_buys_hashrate_only_once() {
    let h = harness(10).await;
    let token = token_of(&h).await;
    let body = serde_json::json!({
        "token": token,
        "pool_url": "stratum+tcp://pool.example:3333",
        "worker_name": "bob.rig1",
    });
    let unspent = || async {
        h.mint
            .check_state(&cdk::nuts::CheckStateRequest {
                ys: h.wallet.get_unspent_proofs().await.unwrap().ys().unwrap(),
            })
            .await
            .unwrap()
            .states
            .iter()
            .all(|s| s.state == cdk::nuts::State::Unspent)
    };

    let picky = serve_checkout_min(&h, Arc::new(OrderBook::new()), 16).await;
    let (code, v) = post_status(&format!("{picky}/checkout/api/redeem"), body.clone()).await;
    assert_eq!(code, 400, "{v}");
    assert_eq!(v["error"], "redeem at least 16 TiH");
    assert!(unspent().await, "a refused redemption spent the token");
    assert!(h.ledger.all().is_empty());

    let checkout = serve_checkout(&h, Arc::new(OrderBook::new())).await;
    let redeem = format!("{checkout}/checkout/api/redeem");
    let first = post_json(&redeem, body.clone()).await;
    assert!(first["redemption_id"].is_string(), "{first}");
    assert!(!unspent().await);
    // While the hashrate is being delivered the token is pending...
    let (code, v) = post_status(&redeem, body.clone()).await;
    assert_eq!((code, v["code"].as_str()), (400, Some("pending")), "{v}");
    // ...and once delivered it is spent.
    let rid: hashu_core::redemption::RedemptionId =
        first["redemption_id"].as_str().unwrap().parse().unwrap();
    opened(&h.ledger, &rid).await;
    h.ledger.credit_share(&rid, 1e8).unwrap();
    let mut last = serde_json::Value::Null;
    let order = format!(
        "{checkout}/checkout/api/order/{}",
        first["order_id"].as_str().unwrap()
    );
    for _ in 0..100 {
        // The order page's poll is what lets the mint finalize the melt.
        get_json(&order).await;
        let (code, v) = post_status(&redeem, body.clone()).await;
        assert_eq!(code, 400, "{v}");
        if v["code"] == "spent" {
            last = v;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(last["code"], "spent", "never reported spent");
    assert_eq!(h.ledger.all().len(), 1, "a spent token opened a redemption");
}

/// A redemption delivered in full has no change to hand back.
#[tokio::test(flavor = "multi_thread")]
async fn order_without_change_reports_none() {
    let h = harness(3).await;
    let checkout = serve_checkout(&h, Arc::new(OrderBook::new())).await;
    let r = post_json(
        &format!("{checkout}/checkout/api/redeem"),
        serde_json::json!({
            "token": token_of(&h).await,
            "pool_url": "stratum+tcp://pool.example:3333",
            "worker_name": "bob.rig1",
        }),
    )
    .await;
    let rid: hashu_core::redemption::RedemptionId =
        r["redemption_id"].as_str().unwrap().parse().unwrap();
    opened(&h.ledger, &rid).await;
    h.ledger.credit_share(&rid, 1e7).unwrap(); // more than 3 TiH
    let o = get_json(&format!(
        "{checkout}/checkout/api/order/{}",
        r["order_id"].as_str().unwrap()
    ))
    .await;
    assert_eq!(o["state"], "completed");
    assert_eq!(o["change"]["state"], "none");
}

async fn post_status(url: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
    let r = reqwest::Client::new()
        .post(url)
        .json(&body)
        .send()
        .await
        .unwrap();
    let code = r.status().as_u16();
    (code, r.json().await.unwrap_or_default())
}

/// The redeemer stops a running redemption from the order page: only the
/// stop secret (derived in the browser from the link's key) works, and the
/// undelivered TiH come back as change on the redeemer's blanks.
#[tokio::test(flavor = "multi_thread")]
async fn redeemer_stops_the_redemption_with_the_link_key() {
    use sha2::{Digest, Sha256};
    let h = harness(10).await;
    let checkout = serve_checkout(&h, Arc::new(OrderBook::new())).await;
    let keyset = h
        .mint
        .keysets()
        .keysets
        .into_iter()
        .find(|k| k.unit == tih_unit() && k.active)
        .unwrap();
    let blanks = PreMintSecrets::blank(keyset.id, Amount::from(10)).unwrap();
    let secret = [7u8; 32];
    let r = post_json(
        &format!("{checkout}/checkout/api/redeem"),
        serde_json::json!({
            "token": token_of(&h).await,
            "pool_url": "stratum+tcp://pool.example:3333",
            "worker_name": "bob.rig1",
            "outputs": blanks.blinded_messages(),
            "stop_hash": hex::encode(Sha256::digest(secret)),
        }),
    )
    .await;
    let order_id = r["order_id"].as_str().unwrap().to_string();
    let rid: hashu_core::redemption::RedemptionId =
        r["redemption_id"].as_str().unwrap().parse().unwrap();
    opened(&h.ledger, &rid).await;
    let order_api = format!("{checkout}/checkout/api/order/{order_id}");
    let o = get_json(&order_api).await;
    assert_eq!(o["can_stop"], true, "{o}");
    assert_eq!(o["floor_tih"], 1);
    // Nothing delivered yet: a stop now charges the 1 TiH floor, returns 9.
    assert_eq!(o["stop_charge_tih"], 1, "{o}");
    assert_eq!(o["stop_change_tih"], 9, "{o}");

    // 0.5 TiH delivered: below the 1 TiH floor only the operator can stop.
    let stop = format!("{order_api}/stop");
    let half = (HASHES_PER_TIH / 2) as f64 / (1u64 << 32) as f64;
    h.ledger.credit_share(&rid, half).unwrap();
    let (code, body) = post_status(
        &stop,
        serde_json::json!({ "stop_secret": hex::encode(secret) }),
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert!(!h.ledger.get(&rid).unwrap().is_finished());

    // 2.5 TiH delivered, then the redeemer stops.
    h.ledger.credit_share(&rid, half * 4.0).unwrap();
    let (code, _) = post_status(
        &stop,
        serde_json::json!({ "stop_secret": hex::encode([8u8; 32]) }),
    )
    .await;
    assert_eq!(code, 403, "a wrong secret can't stop it");
    let (code, _) = post_status(&stop, serde_json::json!({})).await;
    assert_eq!(code, 400);
    assert!(!h.ledger.get(&rid).unwrap().is_finished());

    let (code, o) = post_status(
        &stop,
        serde_json::json!({ "stop_secret": hex::encode(secret) }),
    )
    .await;
    assert_eq!(code, 200, "{o}");
    assert_eq!(o["state"], "settled");
    assert_eq!(o["spent_tih"], 3);
    assert_eq!(o["change"]["state"], "ready", "{o}");
    assert_eq!(o["change"]["tih"], 7);
    // Stopping again changes nothing.
    let (code, again) = post_status(
        &stop,
        serde_json::json!({ "stop_secret": hex::encode(secret) }),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(again["change"]["tih"], 7);

    // The change is on the redeemer's blanks: 7 = 1 + 2 + 4.
    let restored: cdk::nuts::RestoreResponse = serde_json::from_value(
        post_json(
            &format!("{}/v1/restore", h.url),
            serde_json::json!({ "outputs": blanks.blinded_messages() }),
        )
        .await,
    )
    .unwrap();
    let mut amounts: Vec<u64> = restored
        .signatures
        .iter()
        .map(|s| u64::from(s.amount))
        .collect();
    amounts.sort();
    assert_eq!(amounts, vec![1, 2, 4]);
}

/// Without a stop hash, only the operator can stop a redemption.
#[tokio::test(flavor = "multi_thread")]
async fn order_without_stop_hash_cannot_be_stopped_by_the_redeemer() {
    let h = harness(4).await;
    let checkout = serve_checkout(&h, Arc::new(OrderBook::new())).await;
    let r = post_json(
        &format!("{checkout}/checkout/api/redeem"),
        serde_json::json!({
            "token": token_of(&h).await,
            "pool_url": "stratum+tcp://pool.example:3333",
            "worker_name": "bob.rig1",
        }),
    )
    .await;
    let rid: hashu_core::redemption::RedemptionId =
        r["redemption_id"].as_str().unwrap().parse().unwrap();
    opened(&h.ledger, &rid).await;
    let order_api = format!(
        "{checkout}/checkout/api/order/{}",
        r["order_id"].as_str().unwrap()
    );
    assert_eq!(get_json(&order_api).await["can_stop"], false);
    let (code, _) = post_status(
        &format!("{order_api}/stop"),
        serde_json::json!({ "stop_secret": hex::encode([7u8; 32]) }),
    )
    .await;
    assert_eq!(code, 403);
    assert!(!h.ledger.get(&rid).unwrap().is_finished());
    // A malformed stop hash is refused before any token is spent.
    let (code, _) = post_status(
        &format!("{checkout}/checkout/api/redeem"),
        serde_json::json!({
            "token": token_of(&h).await,
            "pool_url": "stratum+tcp://pool.example:3333",
            "worker_name": "bob.rig1",
            "stop_hash": "nope",
        }),
    )
    .await;
    assert_eq!(code, 400);
}

/// The redeemer can't stop before the floor is delivered (#83): here a
/// 1 TiH redemption at the 1 TiH floor with nothing delivered.
#[tokio::test(flavor = "multi_thread")]
async fn redeemer_cannot_stop_before_the_floor() {
    use sha2::{Digest, Sha256};
    let h = harness(1).await;
    let checkout = serve_checkout(&h, Arc::new(OrderBook::new())).await;
    let keyset = h
        .mint
        .keysets()
        .keysets
        .into_iter()
        .find(|k| k.unit == tih_unit() && k.active)
        .unwrap();
    let blanks = PreMintSecrets::blank(keyset.id, Amount::from(1)).unwrap();
    let secret = [9u8; 32];
    let r = post_json(
        &format!("{checkout}/checkout/api/redeem"),
        serde_json::json!({
            "token": token_of(&h).await,
            "pool_url": "stratum+tcp://pool.example:3333",
            "worker_name": "bob.rig1",
            "outputs": blanks.blinded_messages(),
            "stop_hash": hex::encode(Sha256::digest(secret)),
        }),
    )
    .await;
    let order_id = r["order_id"].as_str().unwrap().to_string();
    let rid: hashu_core::redemption::RedemptionId =
        r["redemption_id"].as_str().unwrap().parse().unwrap();
    opened(&h.ledger, &rid).await;
    let order_api = format!("{checkout}/checkout/api/order/{order_id}");
    let o = get_json(&order_api).await;
    assert_eq!(o["stop_change_tih"], 0, "{o}");

    let (code, body) = post_status(
        &format!("{order_api}/stop"),
        serde_json::json!({ "stop_secret": hex::encode(secret) }),
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert!(body.to_string().contains("operator"), "{body}");
    assert!(!h.ledger.get(&rid).unwrap().is_finished());
}

/// A wallet that melted with `stop_hash` pauses, resumes and stops its
/// redemption at `/checkout/api/redemption/{id}/...` with the secret, and
/// its own melt flow picks up the change.
#[tokio::test(flavor = "multi_thread")]
async fn wallet_pauses_resumes_and_stops_with_its_stop_key() {
    use sha2::{Digest, Sha256};
    let h = harness(10).await;
    let checkout = serve_checkout(&h, Arc::new(OrderBook::new())).await;
    let secret = [5u8; 32];
    let (quote_id, rid) = redeem_all_with(&h, 10, Some(hex::encode(Sha256::digest(secret)))).await;
    let base = format!("{checkout}/checkout/api/redemption/{rid}");
    let info = get_json(&format!("{checkout}/checkout/api/info")).await;
    assert_eq!(info["redeemer_controls"], true);
    let status = get_json(&base).await;
    assert_eq!(status["can_stop"], true);
    assert_eq!(status["paused"], false);
    let key = serde_json::json!({ "stop_secret": hex::encode(secret) });

    // A wrong key or a bad action does nothing.
    let (code, _) = post_status(
        &format!("{base}/pause"),
        serde_json::json!({ "stop_secret": hex::encode([6u8; 32]) }),
    )
    .await;
    assert_eq!(code, 403);
    let (code, _) = post_status(&format!("{base}/melt"), key.clone()).await;
    assert_eq!(code, 404);
    assert!(!h.ledger.get(&rid).unwrap().is_paused());

    let v = post_json(&format!("{base}/pause"), key.clone()).await;
    assert_eq!(v["paused"], true);
    assert_eq!(v["paused_by"], "redeemer");
    assert!(h.ledger.get(&rid).unwrap().is_paused());
    let v = post_json(&format!("{base}/resume"), key.clone()).await;
    assert_eq!(v["paused"], false);
    // When it opened and the pause, in Unix ms, for the wallet's
    // hashing-time figures.
    let opened = v["opened_ms"].as_u64().unwrap();
    let pauses = v["pauses"].as_array().unwrap();
    assert_eq!(pauses.len(), 1);
    let (from, to) = (
        pauses[0]["from_ms"].as_u64().unwrap(),
        pauses[0]["to_ms"].as_u64().unwrap(),
    );
    assert!(opened <= from && from <= to && to <= v["now_ms"].as_u64().unwrap());

    // 1.5 TiH to the first pool, then change pools: same redemption, new
    // pool from now on.
    let tih = HASHES_PER_TIH as f64 / (1u64 << 32) as f64;
    h.ledger.credit_share(&rid, 1.5 * tih).unwrap();
    let mut body = key.clone();
    body["pool_url"] = "stratum+tcp://other.example:3333".into();
    body["worker_name"] = "carol.rig".into();
    let v = post_json(&format!("{base}/pool"), body.clone()).await;
    assert_eq!(v["pool_url"], "stratum+tcp://other.example:3333");
    assert_eq!(v["worker_name"], "carol.rig");
    body["pool_url"] = "http://nope".into();
    let (code, _) = post_status(&format!("{base}/pool"), body).await;
    assert_eq!(code, 400);

    // 2 TiH more on the new pool (3.5 delivered), then the redeemer
    // stops: 4 charged, 6 back.
    h.ledger.credit_share(&rid, 2.0 * tih).unwrap();
    let per_pool = get_json(&base).await["pool_tih"].clone();
    assert_eq!(
        per_pool,
        serde_json::json!([
            { "pool_url": "stratum+tcp://pool.example:3333", "worker_name": "bob.rig1", "tih": 2 },
            { "pool_url": "stratum+tcp://other.example:3333", "worker_name": "carol.rig", "tih": 2 },
        ])
    );
    assert_eq!(
        get_json(&base).await["stop_refusal"],
        serde_json::Value::Null
    );
    let v = post_json(&format!("{base}/stop"), key.clone()).await;
    assert_eq!(v["state"], "settled");
    assert_eq!(v["change_tih"], 6);
    assert_eq!(paid_state(&h, &quote_id).await, MeltQuoteState::Paid);
    assert_eq!(u64::from(h.wallet.total_balance().await.unwrap()), 6);
    // Ended: nothing more to do.
    let (code, _) = post_status(&format!("{base}/pause"), key).await;
    assert_eq!(code, 409);
}

/// Without a stop key in the melt request, the wallet's redemption can
/// only be stopped by the operator.
#[tokio::test(flavor = "multi_thread")]
async fn wallet_redemption_without_stop_key_cannot_be_paused() {
    let h = harness(4).await;
    let checkout = serve_checkout(&h, Arc::new(OrderBook::new())).await;
    let (_, rid) = redeem_all(&h, 4).await;
    let base = format!("{checkout}/checkout/api/redemption/{rid}");
    assert_eq!(get_json(&base).await["can_stop"], false);
    let (code, _) = post_status(
        &format!("{base}/pause"),
        serde_json::json!({ "stop_secret": hex::encode([5u8; 32]) }),
    )
    .await;
    assert_eq!(code, 403);
}

/// While the operator has a redemption paused, the redeemer can't resume
/// it, but may stop it before the floor (nothing is being delivered, as in
/// downtime) and gets everything back.
#[tokio::test(flavor = "multi_thread")]
async fn operator_pause_blocks_resume_and_waives_the_floor() {
    use hashu_core::redemption::Pauser;
    use sha2::{Digest, Sha256};
    let h = harness(4).await;
    let checkout = serve_checkout(&h, Arc::new(OrderBook::new())).await;
    let secret = [5u8; 32];
    let (quote_id, rid) = redeem_all_with(&h, 4, Some(hex::encode(Sha256::digest(secret)))).await;
    let base = format!("{checkout}/checkout/api/redemption/{rid}");
    let key = serde_json::json!({ "stop_secret": hex::encode(secret) });
    // Floor is 1 TiH and nothing is delivered: no stop yet.
    assert!(get_json(&base).await["stop_refusal"].is_string());
    h.ledger.pause(&rid, Pauser::Operator).unwrap();
    let v = get_json(&base).await;
    assert_eq!(v["paused_by"], "operator");
    assert_eq!(v["stop_refusal"], serde_json::Value::Null);
    let (code, _) = post_status(&format!("{base}/resume"), key.clone()).await;
    assert_eq!(code, 409);
    // Pausing again as the redeemer leaves the operator's pause in place.
    let v = post_json(&format!("{base}/pause"), key.clone()).await;
    assert_eq!(v["paused_by"], "operator");
    let v = post_json(&format!("{base}/stop"), key).await;
    assert_eq!(v["state"], "settled");
    assert_eq!(paid_state(&h, &quote_id).await, MeltQuoteState::Paid);
}

/// The mint and the checkout on one listener, as `hashu mint run` serves
/// them, so a payment request's POST target (under the public URL) reaches
/// the checkout. Returns the shared URL and the checkout state.
async fn serve_mine(h: &Harness) -> (String, Arc<CheckoutState>) {
    serve_mine_with(h, Arc::new(MintControls::new(0)), None).await
}

/// [`serve_mine`] with the operator's `controls` and, if given, a sat inbox.
async fn serve_mine_with(
    h: &Harness,
    controls: Arc<MintControls>,
    inbox: Option<Arc<hashu_cli::sat_mints::SatInbox>>,
) -> (String, Arc<CheckoutState>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let meter = Arc::new(HashrateMeter::new(
        Arc::new(ProxyMetrics::default()),
        h.ledger.clone(),
        Duration::from_secs(60),
    ));
    let state = CheckoutState::new(
        h.url.clone(),
        url.clone(),
        controls,
        None,
        None,
        vec!["bolt11".into()],
        2,
        1000,
        h.ledger.clone(),
        h.mint.clone(),
        meter,
        Arc::new(OrderBook::new()),
    );
    let state = Arc::new(match inbox {
        Some(i) => state.with_sat_inbox(i),
        None => state,
    });
    let app = cdk_axum::create_mint_router(h.mint.clone(), vec![HASHRATE.to_string()])
        .await
        .unwrap()
        .merge(hashu_cli::checkout::router(state.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, state)
}

async fn post_raw(url: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
    let r = reqwest::Client::new()
        .post(url)
        .json(&body)
        .send()
        .await
        .unwrap();
    let code = r.status().as_u16();
    (code, r.json().await.unwrap_or_default())
}

/// Whether the mint still counts every proof in `proofs` as unspent.
async fn all_unspent(h: &Harness, proofs: &cdk::nuts::Proofs) -> bool {
    let state = h
        .mint
        .check_state(&cdk::nuts::CheckStateRequest {
            ys: proofs.ys().unwrap(),
        })
        .await
        .unwrap();
    state
        .states
        .iter()
        .all(|s| s.state == cdk::nuts::State::Unspent)
}

/// A stock cdk wallet redeems by paying the mine's NUT-18 request: it
/// knows nothing of the `hashrate` melt, it just pays a `creqA` over HTTP
/// POST. The mine melts the TiH as hashrate to the pool stored with the
/// request, with the blanks the page made for change.
#[tokio::test(flavor = "multi_thread")]
async fn stock_wallet_redeems_by_paying_a_payment_request() {
    use cdk::nuts::nut18::{PaymentRequest, TransportType};
    let h = harness(10).await;
    let (mine, _) = serve_mine(&h).await;
    let api = format!("{mine}/checkout/api/redeem-request");

    // Refusals before anything is stored.
    let pool = |extra: serde_json::Value| {
        let mut v = serde_json::json!({
            "pool_url": "stratum+tcp://pool.example:3333",
            "worker_name": "bob.rig1",
        });
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    };
    for (body, needle) in [
        (pool(serde_json::json!({})), "positive whole number"),
        (pool(serde_json::json!({ "amount_tih": 1 })), "at least 2"),
        (
            pool(serde_json::json!({ "amount_tih": 1001 })),
            "at most 1000",
        ),
        (
            pool(serde_json::json!({ "amount_tih": 2.5 })),
            "positive whole number",
        ),
        (
            serde_json::json!({ "pool_url": "http://x", "worker_name": "w", "amount_tih": 8 }),
            "pool must be",
        ),
    ] {
        let (code, v) = post_raw(&api, body).await;
        assert_eq!(code, 400, "{v}");
        assert!(
            v["error"].as_str().unwrap().contains(needle),
            "{needle}: {v}"
        );
    }

    // The page's blanks for change, as on a pasted-token redemption.
    let keyset = h
        .mint
        .keysets()
        .keysets
        .into_iter()
        .find(|k| k.unit == tih_unit() && k.active)
        .unwrap();
    let blanks = PreMintSecrets::blank(keyset.id, Amount::from(8)).unwrap();
    let created = post_json(
        &api,
        pool(serde_json::json!({ "amount_tih": 8, "outputs": blanks.blinded_messages() })),
    )
    .await;
    let id = created["id"].as_str().unwrap().to_string();
    assert!(created["qr"].as_str().unwrap().starts_with("<svg"));
    let req = PaymentRequest::from_str(created["request"].as_str().unwrap()).unwrap();
    assert_eq!(req.payment_id.as_deref(), Some(id.as_str()));
    assert_eq!(req.amount.map(u64::from), Some(8));
    assert_eq!(req.unit, Some(CurrencyUnit::Custom("tih".into())));
    assert_eq!(req.mints, vec![MintUrl::from_str(&mine).unwrap()]);
    assert_eq!(req.transports[0]._type, TransportType::HttpPost);
    assert_eq!(
        req.transports[0].target,
        format!("{mine}/checkout/api/redeem-request/{id}/pay")
    );
    let status_url = format!("{api}/{id}");
    assert_eq!(get_json(&status_url).await["state"], "unpaid");

    // A stock wallet at the mine's public URL pays it.
    let stock = funded_wallet(&mine, 10).await;
    stock
        .prepare_pay_request(req.clone(), None)
        .await
        .unwrap()
        .confirm()
        .await
        .unwrap();
    assert_eq!(u64::from(stock.total_balance().await.unwrap()), 2);
    let paid = get_json(&status_url).await;
    assert_eq!(paid["state"], "paid", "{paid}");
    assert_eq!(paid["amount_tih"], 8);
    let rid: hashu_core::redemption::RedemptionId =
        paid["redemption_id"].as_str().unwrap().parse().unwrap();
    let r = opened(&h.ledger, &rid).await;
    assert_eq!(r.pool_url, "stratum+tcp://pool.example:3333");
    assert_eq!(r.worker_name, "bob.rig1");
    assert_eq!(r.amount_tih, 8);
    let order = get_json(&format!(
        "{mine}/checkout/api/order/{}",
        paid["order_id"].as_str().unwrap()
    ))
    .await;
    assert_eq!(order["change"]["state"], "open", "{order}");

    // Paid once: another payment is refused and spends nothing.
    let left = stock.get_unspent_proofs().await.unwrap();
    let payload =
        |id: &str| serde_json::json!({ "id": id, "mint": mine, "unit": "tih", "proofs": left });
    let (code, v) = post_raw(&format!("{api}/{id}/pay"), payload(&id)).await;
    assert_eq!(code, 409, "{v}");
    assert!(all_unspent(&h, &left).await);

    // Too little for a request: refused, nothing spent, and it stays payable.
    let small = post_json(&api, pool(serde_json::json!({ "amount_tih": 4 }))).await;
    let small_id = small["id"].as_str().unwrap();
    let (code, v) = post_raw(&format!("{api}/{small_id}/pay"), payload(small_id)).await;
    assert_eq!(code, 400, "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("holds 2 unspent"),
        "{v}"
    );
    assert!(all_unspent(&h, &left).await);
    assert_eq!(
        get_json(&format!("{api}/{small_id}")).await["state"],
        "unpaid"
    );

    // Payloads that don't fit the request.
    let (code, v) = post_raw(&format!("{api}/{small_id}/pay"), payload(&id)).await;
    assert_eq!(code, 400, "{v}");
    assert!(v["error"]
        .as_str()
        .unwrap()
        .contains("another payment request"));
    let mut sat = payload(small_id);
    sat["unit"] = "sat".into();
    let (code, _) = post_raw(&format!("{api}/{small_id}/pay"), sat).await;
    assert_eq!(code, 400);
    let mut empty = payload(small_id);
    empty["proofs"] = serde_json::json!([]);
    let (code, _) = post_raw(&format!("{api}/{small_id}/pay"), empty).await;
    assert_eq!(code, 400);
    let (code, _) = post_raw(
        &format!("{api}/{small_id}/pay"),
        serde_json::json!({ "x": 1 }),
    )
    .await;
    assert_eq!(code, 400);
    for bad in ["nope", &"0".repeat(32)] {
        let (code, _) = post_raw(&format!("{api}/{bad}/pay"), payload(bad)).await;
        assert_eq!(code, 404, "{bad}");
        let r = reqwest::get(format!("{api}/{bad}")).await.unwrap();
        assert_eq!(r.status(), 404);
    }
    assert!(all_unspent(&h, &left).await);

    // Browsers on other origins may post the payment (Cashu.me does).
    let pre = reqwest::Client::new()
        .request(reqwest::Method::OPTIONS, format!("{api}/{small_id}/pay"))
        .send()
        .await
        .unwrap();
    assert_eq!(pre.status(), 204);
    assert_eq!(pre.headers()["access-control-allow-origin"], "*");
}

/// The progress page reports how many rigs are on an open redemption and,
/// once any has a rate, their summed hashrate (what the operator sees);
/// null before that and once paused.
#[tokio::test(flavor = "multi_thread")]
async fn progress_reports_the_rigs_hashrate() {
    use hashu_core::redemption::Pauser;
    use hashu_proxy::credit::ConnectionId;
    use hashu_proxy::router::Router;
    let h = harness(4).await;
    let (mine, state) = serve_mine(&h).await;
    let (_, rid) = redeem_all(&h, 4).await;
    let base = format!("{mine}/checkout/api/redemption/{rid}");
    // No router: no rigs to report.
    let v = get_json(&base).await;
    assert_eq!(v["rigs_hashrate_hs"], serde_json::Value::Null);

    let router = Arc::new(Router::new("default:3333", h.ledger.clone()));
    let _ = state.router.set(router.clone());
    let rig = serde_json::json!(["acct.rig1", "x"]);
    router.assign_with(ConnectionId::next(), Some(&rig));
    let v = get_json(&base).await;
    assert_eq!(v["rigs"], 1);
    // On it, but too few shares for a rate yet.
    assert_eq!(v["rigs_hashrate_hs"], serde_json::Value::Null);
    h.ledger.pause(&rid, Pauser::Operator).unwrap();
    assert_eq!(
        get_json(&base).await["rigs_hashrate_hs"],
        serde_json::Value::Null
    );
}

/// What the mine owes stays what holders can still claim through a
/// redemption: no more while it runs (its inputs are owed once, as the
/// open redemption), and only the change once it has settled.
#[tokio::test(flavor = "multi_thread")]
async fn owed_counts_a_running_redemption_once() {
    use hashu_cli::operator::obligations_for;
    let owed = |h: &Harness| {
        let (mint, ledger) = (h.mint.clone(), h.ledger.clone());
        async move { obligations_for(&mint, &ledger, None, None).await.unwrap() }
    };
    let h = harness(10).await;
    assert_eq!(owed(&h).await.total_owed(), 10.0);

    let (quote_id, rid) = redeem_all(&h, 10).await;
    let o = owed(&h).await;
    assert_eq!((o.in_circulation, o.melting, o.open_count), (0, 10, 1));
    assert_eq!(o.total_owed(), 10.0, "{o:?}");

    // 3.5 TiH delivered: 6.5 left to deliver.
    let half_share = (HASHES_PER_TIH * 7 / 2) as f64 / (1u64 << 32) as f64;
    h.ledger.credit_share(&rid, half_share).unwrap();
    assert_eq!(owed(&h).await.total_owed(), 6.5);

    // Settled: 4 charged, 6 back as change once the melt is final.
    h.ledger.settle(&rid).unwrap();
    assert_eq!(paid_state(&h, &quote_id).await, MeltQuoteState::Paid);
    let o = owed(&h).await;
    assert_eq!((o.signed, o.spent, o.melting), (16, 10, 0), "{o:?}");
    assert_eq!(o.total_owed(), 6.0);
    assert_eq!(u64::from(h.wallet.total_balance().await.unwrap()), 6);
}

/// Payment requests name only this mine (no `mp`), and TiH from another
/// mine is refused with that mine named and nothing spent at either.
#[tokio::test(flavor = "multi_thread")]
async fn payment_requests_take_only_this_mines_tih() {
    use cdk::nuts::nut18::PaymentRequest;
    let h = harness(10).await;
    let (mine, _) = serve_mine(&h).await;
    let api = format!("{mine}/checkout/api/redeem-request");
    let ask = |amount: u64| {
        let api = api.clone();
        async move {
            let v = post_json(
                &api,
                serde_json::json!({
                    "pool_url": "stratum+tcp://pool.example:3333",
                    "worker_name": "bob.rig1",
                    "amount_tih": amount,
                }),
            )
            .await;
            let req = PaymentRequest::from_str(v["request"].as_str().unwrap()).unwrap();
            (v["id"].as_str().unwrap().to_string(), req)
        }
    };

    // TiH from another mine: refused before anything is spent there.
    let other = harness(4).await;
    let foreign = funded_wallet(&other.url, 4).await;
    let proofs = foreign.get_unspent_proofs().await.unwrap();
    let (id, req) = ask(4).await;
    assert_eq!(req.mint_preferred, None);
    let paid = async {
        foreign
            .prepare_pay_request(req, None)
            .await?
            .confirm()
            .await
    }
    .await;
    assert!(paid.is_err(), "another mine's TiH paid the request");
    let (code, v) = post_raw(
        &format!("{api}/{id}/pay"),
        serde_json::json!({ "id": id, "mint": other.url, "unit": "tih", "proofs": proofs }),
    )
    .await;
    assert_eq!(code, 400, "{v}");
    assert_eq!(v["code"], "wrong_mint");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains(&format!("({})", other.url)),
        "{v}"
    );
    assert!(all_unspent(&other, &proofs).await);
    assert_eq!(get_json(&format!("{api}/{id}")).await["state"], "unpaid");
}

/// A plain Cashu mint in `sat` with a fake Lightning node, served over
/// HTTP: a mint the operator may trust.
async fn sat_mint() -> String {
    let mut b = MintBuilder::new(Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()));
    b.configure_unit(
        CurrencyUnit::Sat,
        UnitConfig {
            amounts: (0..16).map(|i| 1u64 << i).collect(),
            input_fee_ppk: 0,
        },
    )
    .unwrap();
    let node = Arc::new(FakeWallet::new(
        cdk::types::FeeReserve {
            min_fee_reserve: 2.into(),
            percent_fee_reserve: 0.0,
        },
        HashMap::new(),
        HashSet::new(),
        0,
        CurrencyUnit::Sat,
    ));
    b.add_payment_processor(
        CurrencyUnit::Sat,
        PaymentMethod::Known(KnownMethod::Bolt11),
        MintMeltLimits::new(1, 1_000_000),
        node,
    )
    .await
    .unwrap();
    let keystore = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let mint = Arc::new(
        b.build_with_seed(keystore, &rand::random::<[u8; 32]>())
            .await
            .unwrap(),
    );
    mint.start().await.unwrap();
    let app = cdk_axum::create_mint_router(mint, vec!["bolt11".to_string()])
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// A wallet holding `sats` at the sat mint `url`.
async fn sat_wallet(url: &str, sats: u64) -> Wallet {
    let wallet = Wallet::new(
        url,
        CurrencyUnit::Sat,
        Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap()),
        std::array::from_fn(|_| rand::random()),
        None,
    )
    .unwrap();
    let quote = wallet
        .mint_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(Amount::from(sats)),
            None,
            None,
        )
        .await
        .unwrap();
    for _ in 0..300 {
        let _ = wallet.check_mint_quote_status(&quote.id).await;
        if wallet
            .mint(&quote.id, SplitTarget::default(), None)
            .await
            .is_ok()
        {
            return wallet;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("sat mint never issued");
}

/// A sat request needs sales open, stock for the amount, and at least one
/// trusted mint that quotes paying the mine's invoice; a trusted mint that
/// doesn't answer is left out of the request.
#[tokio::test(flavor = "multi_thread")]
async fn sat_requests_need_sales_open_stock_and_a_mint_that_quotes() {
    use hashu_cli::sat_mints::SatInbox;
    let h = harness(4).await;
    let capacity = Arc::new(hashu_mint::capacity::CapacityBook::new());
    capacity.set_limit(Some(false));
    let controls = Arc::new(MintControls::with_capacity(0, capacity.clone()));
    let inbox = Arc::new(SatInbox::in_memory(&[8u8; 64]).await.unwrap());
    let (mine, _) = serve_mine_with(&h, controls.clone(), Some(inbox.clone())).await;
    let api = format!("{mine}/checkout/api/redeem-request");
    let body = serde_json::json!({
        "pool_url": "stratum+tcp://pool.example:3333",
        "worker_name": "bob.rig1",
        "amount_tih": 8,
        "unit": "sat",
    });

    // Only a trusted mint that doesn't answer: nothing can quote.
    let dead = "http://127.0.0.1:9";
    controls.add_trusted_sat_mint(dead).unwrap();
    let (code, v) = post_raw(&api, body.clone()).await;
    assert_eq!(code, 502, "{v}");
    let e = v["error"].as_str().unwrap();
    assert!(
        e.contains("none of the sat mints") && e.contains(dead),
        "{v}"
    );

    // With one that answers, the request names only that one.
    let live = sat_mint().await;
    controls.add_trusted_sat_mint(&live).unwrap();
    let created = post_json(&api, body.clone()).await;
    assert_eq!(created["mints"], serde_json::json!([live]));
    assert_eq!(inbox.balance(&live).await.unwrap(), 0);

    // Paused sales refuse it.
    controls.set_issuance_paused(true);
    let (code, v) = post_raw(&api, body.clone()).await;
    assert_eq!(code, 503, "{v}");
    assert!(v["error"].as_str().unwrap().contains("paused"), "{v}");
    controls.set_issuance_paused(false);

    // So does an amount beyond the stock.
    capacity.set_limit(Some(true));
    let (code, v) = post_raw(&api, body.clone()).await;
    assert_eq!(code, 409, "{v}");
}

/// A redemption bought with sats from a mint the operator trusts: a stock
/// cdk wallet pays the sat request, the mine melts the sats into its own
/// invoice, mints the TiH and opens the redemption. Sats from any other
/// mint, too few sats, or a mine with no trusted mints: refused, nothing
/// spent.
#[tokio::test(flavor = "multi_thread")]
async fn a_redemption_bought_with_sats_from_a_trusted_mint() {
    use cdk::nuts::nut18::PaymentRequest;
    use hashu_cli::sat_mints::SatInbox;
    let h = harness(4).await;
    let trusted = sat_mint().await;
    let untrusted = sat_mint().await;
    let capacity = Arc::new(hashu_mint::capacity::CapacityBook::new());
    capacity.set_limit(Some(false));
    let controls = Arc::new(MintControls::with_capacity(0, capacity));
    let inbox = Arc::new(SatInbox::in_memory(&[7u8; 64]).await.unwrap());
    let (mine, _) = serve_mine_with(&h, controls.clone(), Some(inbox.clone())).await;
    let api = format!("{mine}/checkout/api/redeem-request");
    let body = |unit: &str| {
        serde_json::json!({
            "pool_url": "stratum+tcp://pool.example:3333",
            "worker_name": "bob.rig1",
            "amount_tih": 8,
            "unit": unit,
        })
    };

    // No trusted mints yet: sats are refused up front.
    let (code, v) = post_raw(&api, body("sat")).await;
    assert_eq!(code, 400, "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("takes no sats"),
        "{v}"
    );
    let (code, _) = post_raw(&api, body("usd")).await;
    assert_eq!(code, 400);

    controls
        .add_trusted_sat_mint(&format!("{trusted}/"))
        .unwrap();
    let created = post_json(&api, body("sat")).await;
    assert_eq!(created["unit"], "sat");
    let amount_sats = created["amount_sats"].as_u64().unwrap();
    assert_eq!(created["mints"], serde_json::json!([trusted]));
    let req = PaymentRequest::from_str(created["request"].as_str().unwrap()).unwrap();
    assert_eq!(req.unit, Some(CurrencyUnit::Sat));
    assert_eq!(req.amount.map(u64::from), Some(amount_sats));
    assert_eq!(req.mints, vec![MintUrl::from_str(&trusted).unwrap()]);
    assert_eq!(req.mint_preferred, None);
    let id = created["id"].as_str().unwrap().to_string();
    let pay = format!("{api}/{id}/pay");

    // Sats from a mint the operator doesn't trust: refused, unspent.
    let stranger = sat_wallet(&untrusted, amount_sats).await;
    let proofs = stranger.get_unspent_proofs().await.unwrap();
    let payload = |mint: &str, proofs: &cdk::nuts::Proofs| serde_json::json!({ "id": id, "mint": mint, "unit": "sat", "proofs": proofs });
    let (code, v) = post_raw(&pay, payload(&untrusted, &proofs)).await;
    assert_eq!(code, 400, "{v}");
    assert!(v["error"].as_str().unwrap().contains("only from"), "{v}");
    // TiH for a sat request: refused.
    let mut tih = payload(&trusted, &proofs);
    tih["unit"] = "tih".into();
    let (code, _) = post_raw(&pay, tih).await;
    assert_eq!(code, 400);

    // Too few sats at the trusted mint: refused, nothing spent there.
    assert!(amount_sats > 2, "{created}");
    let short = sat_wallet(&trusted, amount_sats - 1).await;
    let few = short.get_unspent_proofs().await.unwrap();
    let (code, v) = post_raw(&pay, payload(&trusted, &few)).await;
    assert_eq!(code, 400, "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("Nothing was spent"),
        "{v}"
    );
    assert_eq!(get_json(&format!("{api}/{id}")).await["state"], "unpaid");
    assert_eq!(
        u64::from(short.total_balance().await.unwrap()),
        amount_sats - 1
    );
    let states = short.check_proofs_spent(few.clone()).await.unwrap();
    assert!(states.iter().all(|s| s.state == cdk::nuts::State::Unspent));

    // A stock wallet at the trusted mint pays the request.
    let payer = sat_wallet(&trusted, amount_sats + 5).await;
    let before = payer.get_unspent_proofs().await.unwrap();
    payer
        .prepare_pay_request(req, None)
        .await
        .unwrap()
        .confirm()
        .await
        .unwrap();
    assert_eq!(u64::from(payer.total_balance().await.unwrap()), 5);
    let paid = get_json(&format!("{api}/{id}")).await;
    assert_eq!(paid["state"], "paid", "{paid}");
    let rid: hashu_core::redemption::RedemptionId =
        paid["redemption_id"].as_str().unwrap().parse().unwrap();
    let r = opened(&h.ledger, &rid).await;
    assert_eq!(r.amount_tih, 8);
    assert_eq!(r.worker_name, "bob.rig1");
    // What the fee reserve didn't need came back as change, to the mine.
    let left = inbox.balance(&trusted).await.unwrap();
    assert!((1..=2).contains(&left), "{left}");

    // Proofs the paying mint has already seen spent: refused there,
    // and the request stays payable.
    let again = post_json(&api, body("sat")).await;
    let id2 = again["id"].as_str().unwrap();
    let pay2 = format!("{api}/{id2}/pay");
    let spent = serde_json::json!({ "id": id2, "mint": trusted, "unit": "sat", "proofs": before });
    let (code, v) = post_raw(&pay2, spent.clone()).await;
    assert_eq!(code, 400, "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("refused these sats"),
        "{v}"
    );

    // The operator stops trusting the mint: the open request no longer
    // takes its sats, and a new sat request is refused.
    assert!(controls.remove_trusted_sat_mint(&trusted));
    let (code, v) = post_raw(&pay2, spent).await;
    assert_eq!(code, 400, "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("no longer takes"),
        "{v}"
    );
    assert!(!controls.remove_trusted_sat_mint(&trusted));
    let (code, _) = post_raw(&api, body("sat")).await;
    assert_eq!(code, 400);
}

/// With a batch melt threshold a sat request costs the invoice's sats
/// alone, names every trusted mint (none is asked for a fee), and the mine
/// keeps the sats it is paid, to melt later with others.
#[tokio::test(flavor = "multi_thread")]
async fn a_redemption_bought_with_held_sats() {
    use cdk::nuts::nut18::PaymentRequest;
    use hashu_cli::sat_mints::SatInbox;
    let h = harness(4).await;
    let trusted = sat_mint().await;
    let capacity = Arc::new(hashu_mint::capacity::CapacityBook::new());
    capacity.set_limit(Some(false));
    let controls = Arc::new(MintControls::with_capacity(0, capacity));
    let inbox = Arc::new(SatInbox::in_memory(&[9u8; 64]).await.unwrap());
    let (mine, _) = serve_mine_with(&h, controls.clone(), Some(inbox.clone())).await;
    let api = format!("{mine}/checkout/api/redeem-request");
    let body = serde_json::json!({
        "pool_url": "stratum+tcp://pool.example:3333",
        "worker_name": "bob.rig1",
        "amount_tih": 8,
        "unit": "sat",
    });
    controls.add_trusted_sat_mint(&trusted).unwrap();
    let at_once = post_json(&api, body.clone()).await["amount_sats"]
        .as_u64()
        .unwrap();

    let dead = "http://127.0.0.1:9";
    controls.add_trusted_sat_mint(dead).unwrap();
    controls.set_sat_melt_at_sats(Some(1_000)).unwrap();
    let created = post_json(&api, body).await;
    let amount_sats = created["amount_sats"].as_u64().unwrap();
    assert_eq!(amount_sats + 2, at_once, "{created}");
    assert_eq!(created["mints"], serde_json::json!([trusted, dead]));
    let req = PaymentRequest::from_str(created["request"].as_str().unwrap()).unwrap();
    let id = created["id"].as_str().unwrap().to_string();

    let payer = sat_wallet(&trusted, amount_sats).await;
    payer
        .prepare_pay_request(req, None)
        .await
        .unwrap()
        .confirm()
        .await
        .unwrap();
    let paid = get_json(&format!("{api}/{id}")).await;
    assert_eq!(paid["state"], "paid", "{paid}");
    let rid: hashu_core::redemption::RedemptionId =
        paid["redemption_id"].as_str().unwrap().parse().unwrap();
    assert_eq!(opened(&h.ledger, &rid).await.amount_tih, 8);
    assert_eq!(inbox.balance(&trusted).await.unwrap(), amount_sats);
}

/// cdk 0.18.7 leaves the change out of a custom method's melt quote answer
/// (it signs and stores it, then answers `change: null`). A wallet reading
/// the quote over HTTP, like the Hashu wallet, must still find it there:
/// the mine's `melt_change` layer puts it back.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_redemptions_quote_answer_carries_its_change() {
    let h = harness(10).await;
    let (quote_id, rid) = redeem_all(&h, 10).await;
    let url = format!("{}/v1/melt/quote/hashrate/{quote_id}", h.url);
    // While it runs, the answer is left alone.
    let mut body: serde_json::Value = reqwest::get(&url).await.unwrap().json().await.unwrap();
    assert_eq!(body["state"], "PENDING");
    assert!(body.get("change").is_none_or(|c| c.is_null()), "{body}");

    let s = h.ledger.settle(&rid).unwrap();
    assert_eq!(s.change_tih, 9);
    for _ in 0..200 {
        body = reqwest::get(&url).await.unwrap().json().await.unwrap();
        if body["state"] == "PAID" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(body["state"], "PAID", "{body}");
    let change = body["change"].as_array().expect("change in the answer");
    let sum: u64 = change.iter().map(|c| c["amount"].as_u64().unwrap()).sum();
    assert_eq!(sum, 9, "{body}");
}

/// Serve `/v1/hashu/redemptions/restore` against the harness mint.
async fn serve_restore(h: &Harness) -> String {
    let state = Arc::new(hashu_cli::redemption_restore::RedemptionRestore::new(
        h.mint.clone(),
        h.ledger.clone(),
        None,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = hashu_cli::redemption_restore::router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("{url}/v1/hashu/redemptions/restore")
}

/// A wallet that lost its database finds its redemptions again from the
/// secrets it can rebuild from its seed: every input of the melt, or
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn redemptions_are_found_from_the_secrets_spent_on_them() {
    let h = harness(10).await;
    let secrets: Vec<String> = h
        .wallet
        .get_unspent_proofs()
        .await
        .unwrap()
        .iter()
        .map(|p| p.secret.to_string())
        .collect();
    assert!(secrets.len() > 1, "need several inputs: {secrets:?}");
    let (quote_id, rid) = redeem_all(&h, 10).await;
    let url = serve_restore(&h).await;

    let v = post_json(&url, serde_json::json!({ "secrets": secrets })).await;
    let found = v["redemptions"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{v}");
    let r = &found[0];
    assert_eq!(r["redemption"], rid.to_string());
    assert_eq!(r["quote"], quote_id);
    assert_eq!(r["state"], "PENDING");
    assert_eq!(
        r["amount"].as_u64().unwrap() + r["fee_reserve"].as_u64().unwrap(),
        10
    );
    assert!(r["request"].as_str().unwrap().contains("bob.rig1"));
    assert!(r["spent_tih"].is_null());

    // Part of the inputs (someone who held one of the vouchers) finds nothing.
    let v = post_json(&url, serde_json::json!({ "secrets": &secrets[1..] })).await;
    assert_eq!(v["redemptions"], serde_json::json!([]));
    // Their public Ys are not secrets: nothing either.
    let ys: Vec<String> = secrets
        .iter()
        .map(|s| cdk::dhke::hash_to_curve(s.as_bytes()).unwrap().to_hex())
        .collect();
    let v = post_json(&url, serde_json::json!({ "secrets": ys })).await;
    assert_eq!(v["redemptions"], serde_json::json!([]));

    // Once it ends, the answer says what it charged.
    let half_share = (HASHES_PER_TIH * 7 / 2) as f64 / (1u64 << 32) as f64;
    h.ledger.credit_share(&rid, half_share).unwrap();
    h.ledger.settle(&rid).unwrap();
    assert_eq!(paid_state(&h, &quote_id).await, MeltQuoteState::Paid);
    let v = post_json(&url, serde_json::json!({ "secrets": secrets })).await;
    assert_eq!(v["redemptions"][0]["state"], "PAID");
    assert_eq!(v["redemptions"][0]["spent_tih"], 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn redemption_restore_refuses_bad_requests() {
    let h = harness(2).await;
    let url = serve_restore(&h).await;
    let c = reqwest::Client::new();
    let r = c
        .post(&url)
        .body("nope")
        .header("content-type", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let long = "x".repeat(2000);
    let r = c
        .post(&url)
        .json(&serde_json::json!({ "secrets": [long] }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let many = vec!["a"; hashu_cli::redemption_restore::MAX_SECRETS + 1];
    let r = c
        .post(&url)
        .json(&serde_json::json!({ "secrets": many }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);
    let r = c
        .request(reqwest::Method::OPTIONS, &url)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
}
