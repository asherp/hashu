//! Sat ecash from a trusted mint buys TiH, end to end, and the mine melts
//! held sats in batches.
//!
//! A real cdk mine over HTTP (fake Lightning rail) with the checkout
//! routes, and a real cdk sat mint (fake Lightning) the operator trusts.
//! Without a batch threshold each payment melts at once (the price carries
//! the paying mint's fee reserve). With one, the mine swaps the payer's
//! sats into its own at that mint, mints the TiH, and melts the whole
//! balance into an invoice from its own node later.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cdk::amount::SplitTarget;
use cdk::mint::{MintBuilder, MintMeltLimits, UnitConfig};
use cdk::nuts::nut00::KnownMethod;
use cdk::nuts::{CurrencyUnit, PaymentMethod, Token};
use cdk::wallet::{ReceiveOptions, Wallet};
use cdk::Amount;
use cdk_fake_wallet::FakeWallet;
use hashu_cli::checkout::CheckoutState;
use hashu_cli::operator::MintControls;
use hashu_cli::orders::OrderBook;
use hashu_cli::sat_mints::SatInbox;
use hashu_core::hashprice::{HashpriceOracle, HashpriceSample, SampleBuffer};
use hashu_core::redemption::RedemptionLedger;
use hashu_mint::capacity::CapacityBook;
use hashu_mint::lightning::{add_lightning_issuance, lightning_issuer};
use hashu_mint::payment::tih_unit;
use hashu_mint::pricing::MsatPerPihFromHashprice;
use hashu_proxy::meter::HashrateMeter;
use hashu_proxy::ProxyMetrics;
use serde_json::{json, Value};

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

fn fake_node(min_fee: u64) -> Arc<FakeWallet> {
    Arc::new(FakeWallet::new(
        cdk::types::FeeReserve {
            min_fee_reserve: min_fee.into(),
            percent_fee_reserve: 0.0,
        },
        HashMap::new(),
        HashSet::new(),
        0,
        CurrencyUnit::Sat,
    ))
}

struct Mine {
    url: String,
    controls: Arc<MintControls>,
    _inbox: Arc<SatInbox>,
}

/// A mine selling TiH over a fake Lightning rail, the checkout on the same
/// listener, taking sats through `inbox`.
async fn mine(inbox: Arc<SatInbox>) -> Mine {
    let ledger = Arc::new(RedemptionLedger::new());
    let mut b = MintBuilder::new(Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()));
    b.configure_unit(
        tih_unit(),
        UnitConfig {
            amounts: (0..21).map(|i| 1u64 << i).collect(),
            input_fee_ppk: 0,
        },
    )
    .unwrap();
    let mut prices = SampleBuffer::new(4, Duration::from_secs(3600));
    prices.push(HashpriceSample::from_sats_per_th_per_day(
        SystemTime::now(),
        48.0,
    ));
    let pricer = MsatPerPihFromHashprice::new(Arc::new(FixedOracle(prices)));
    let b = add_lightning_issuance(
        b,
        lightning_issuer(pricer, fake_node(1)),
        MintMeltLimits::new(1, 1 << 20),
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

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let meter = Arc::new(HashrateMeter::new(
        Arc::new(ProxyMetrics::default()),
        ledger.clone(),
        Duration::from_secs(60),
    ));
    let capacity = Arc::new(CapacityBook::new());
    capacity.set_limit(Some(false));
    let controls = Arc::new(MintControls::with_capacity(0, capacity));
    let state = Arc::new(
        CheckoutState::new(
            url.clone(),
            url.clone(),
            controls.clone(),
            None,
            None,
            vec!["bolt11".into()],
            2,
            1 << 20,
            ledger,
            mint.clone(),
            meter,
            Arc::new(OrderBook::new()),
        )
        .with_sat_inbox(inbox.clone()),
    );
    let app = cdk_axum::create_mint_router(mint.clone(), vec!["bolt11".to_string()])
        .await
        .unwrap()
        .merge(hashu_cli::checkout::router(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Mine {
        url,
        controls,
        _inbox: inbox,
    }
}

/// A cdk mint of sats over fake Lightning, with a 2 sat fee reserve.
async fn sat_mint() -> String {
    let mut b = MintBuilder::new(Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()));
    b.configure_unit(
        CurrencyUnit::Sat,
        UnitConfig {
            amounts: (0..21).map(|i| 1u64 << i).collect(),
            input_fee_ppk: 0,
        },
    )
    .unwrap();
    b.add_payment_processor(
        CurrencyUnit::Sat,
        PaymentMethod::Known(KnownMethod::Bolt11),
        MintMeltLimits::new(1, 1_000_000),
        fake_node(2),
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

/// A wallet in `unit` at `url`.
fn wallet(url: &str, unit: CurrencyUnit) -> Wallet {
    Wallet::new(
        url,
        unit,
        futures_lite_block(cdk_sqlite::wallet::memory::empty()),
        std::array::from_fn(|_| rand::random()),
        None,
    )
    .unwrap()
}

fn futures_lite_block<
    F: std::future::Future<Output = Result<T, E>>,
    T: Send + Sync + 'static,
    E: std::fmt::Debug,
>(
    f: F,
) -> Arc<T> {
    Arc::new(tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(f).unwrap()
    }))
}

/// Proofs worth exactly `sats` at the sat mint `url`.
async fn sats(url: &str, sats: u64) -> cdk::nuts::Proofs {
    let w = wallet(url, CurrencyUnit::Sat);
    let quote = w
        .mint_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(Amount::from(sats)),
            None,
            None,
        )
        .await
        .unwrap();
    for _ in 0..300 {
        let _ = w.check_mint_quote_status(&quote.id).await;
        if let Ok(p) = w.mint(&quote.id, SplitTarget::default(), None).await {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("sat mint never issued");
}

async fn post(url: &str, body: Value) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(url)
        .json(&body)
        .send()
        .await
        .unwrap();
    let code = r.status().as_u16();
    (code, r.json().await.unwrap_or_default())
}

async fn get(url: &str) -> (u16, Value) {
    let r = reqwest::get(url).await.unwrap();
    let code = r.status().as_u16();
    (code, r.json().await.unwrap_or_default())
}

fn error(v: &Value) -> String {
    v["error"].as_str().unwrap_or_default().to_string()
}

const TIH: u64 = 1 << 19;

/// Without a threshold each purchase melts at once and costs the fee
/// reserve on top; with one the mine holds the sats, the price is the
/// invoice alone, and the batch melts into the mine's node by hand or at
/// the threshold.
#[tokio::test(flavor = "multi_thread")]
async fn sats_buy_tih_and_held_sats_melt_in_batches() {
    let inbox = Arc::new(
        SatInbox::in_memory(&[3u8; 64])
            .await
            .unwrap()
            .with_node(fake_node(1)),
    );
    let m = mine(inbox.clone()).await;
    let quote_url = format!("{}/checkout/api/sats/quote", m.url);
    let pay_url = format!("{}/checkout/api/sats/pay", m.url);
    let trusted = sat_mint().await;
    let stranger = sat_mint().await;

    // No trusted mint: no quote.
    let (code, v) = post(&quote_url, json!({ "amount_tih": TIH })).await;
    assert_eq!(code, 400, "{v}");
    assert!(error(&v).contains("takes no sats"), "{v}");
    m.controls.add_trusted_sat_mint(&trusted).unwrap();
    // Out of range amounts.
    for a in [json!(1023), json!("x"), json!((1u64 << 20) + 1)] {
        let (code, v) = post(&quote_url, json!({ "amount_tih": a })).await;
        assert_eq!(code, 400, "{v}");
    }
    let (code, _) = post(&quote_url, json!(1)).await;
    assert_eq!(code, 400);
    let info = get(&format!("{}/checkout/api/info", m.url)).await.1;
    assert_eq!(info["sats_held"], false);

    // Melt at once: invoice plus the trusted mint's 2 sat reserve.
    let (code, at_once) = post(&quote_url, json!({ "amount_tih": TIH })).await;
    assert_eq!(code, 200, "{at_once}");
    assert_eq!(at_once["held"], false);
    assert_eq!(at_once["mints"], json!([trusted]));
    let at_once_sats = at_once["amount_sats"].as_u64().unwrap();
    let proofs = sats(&trusted, at_once_sats).await;
    let (code, v) = post(
        &pay_url,
        json!({ "quote": at_once["quote"], "mint": trusted, "proofs": proofs }),
    )
    .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["amount_tih"], TIH);
    assert_eq!(v["held"], false);
    // What the reserve didn't need stays with the mine.
    assert!(inbox.balance(&trusted).await.unwrap() <= 2);
    let reserve_change = inbox.balance(&trusted).await.unwrap();

    // Batches: the price drops to the invoice alone.
    m.controls.set_sat_melt_at_sats(Some(1_000_000)).unwrap();
    let info = get(&format!("{}/checkout/api/info", m.url)).await.1;
    assert_eq!(info["sats_held"], true);
    let (code, q) = post(&quote_url, json!({ "amount_tih": TIH })).await;
    assert_eq!(code, 200, "{q}");
    assert_eq!(q["held"], true);
    let price = q["amount_sats"].as_u64().unwrap();
    assert_eq!(price + 2, at_once_sats, "{q} vs {at_once}");
    let id = q["quote"].as_str().unwrap().to_string();
    let status = format!("{quote_url}/{id}");
    assert_eq!(get(&status).await.1["state"], "unpaid");

    // Refused, nothing spent: no proofs, an unknown quote, another mint,
    // too few sats.
    let (code, v) = post(
        &pay_url,
        json!({ "quote": id, "mint": trusted, "proofs": [] }),
    )
    .await;
    assert_eq!(code, 400, "{v}");
    let (code, _) = post(&pay_url, json!({ "nope": 1 })).await;
    assert_eq!(code, 400);
    let few = sats(&trusted, price - 1).await;
    let (code, v) = post(
        &pay_url,
        json!({ "quote": "nope", "mint": trusted, "proofs": few }),
    )
    .await;
    assert_eq!(code, 404, "{v}");
    assert_eq!(get(&format!("{quote_url}/nope")).await.0, 404);
    let theirs = sats(&stranger, price).await;
    let (code, v) = post(
        &pay_url,
        json!({ "quote": id, "mint": stranger, "proofs": theirs }),
    )
    .await;
    assert_eq!(code, 400, "{v}");
    assert!(error(&v).contains("only from"), "{v}");
    let (code, v) = post(
        &pay_url,
        json!({ "quote": id, "mint": trusted, "proofs": few }),
    )
    .await;
    assert_eq!(code, 400, "{v}");
    assert!(error(&v).contains(&format!("costs {price} sats")), "{v}");
    assert!(error(&v).contains("Nothing was spent"), "{v}");

    // Paid: a TiH token any cdk wallet receives; the mine holds the sats.
    let proofs = sats(&trusted, price).await;
    let (code, v) = post(
        &pay_url,
        json!({ "quote": id, "mint": trusted, "proofs": proofs.clone() }),
    )
    .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["held"], true);
    let token = Token::from_str(v["token"].as_str().unwrap()).unwrap();
    let buyer = wallet(&m.url, tih_unit());
    let got = buyer
        .receive(&token.to_string(), ReceiveOptions::default())
        .await
        .unwrap();
    assert_eq!(u64::from(got), TIH);
    assert_eq!(
        inbox.balance(&trusted).await.unwrap(),
        reserve_change + price
    );
    // Asked again: the same answer; paid twice: refused.
    let again = get(&status).await.1;
    assert_eq!(again["state"], "paid");
    assert_eq!(again["token"], v["token"]);
    let (code, v) = post(
        &pay_url,
        json!({ "quote": id, "mint": trusted, "proofs": proofs }),
    )
    .await;
    assert_eq!(code, 409, "{v}");

    // The same proofs on a new quote: the mint has them spent.
    let (_, q2) = post(&quote_url, json!({ "amount_tih": TIH })).await;
    let spent = sats(&trusted, price).await;
    let (code, v) = post(
        &pay_url,
        json!({ "quote": q2["quote"], "mint": trusted, "proofs": spent.clone() }),
    )
    .await;
    assert_eq!(code, 200, "{v}");
    let (_, q3) = post(&quote_url, json!({ "amount_tih": TIH })).await;
    let (code, v) = post(
        &pay_url,
        json!({ "quote": q3["quote"], "mint": trusted, "proofs": spent }),
    )
    .await;
    assert_eq!(code, 400, "{v}");
    assert!(error(&v).contains("refused these sats"), "{v}");
    // That quote is still open.
    assert_eq!(
        get(&format!("{quote_url}/{}", q3["quote"].as_str().unwrap()))
            .await
            .1["state"],
        "unpaid"
    );

    // Melted by hand: everything held, less the fee, reaches the node.
    let held = inbox.balance(&trusted).await.unwrap();
    assert_eq!(inbox.held().await.unwrap().values().sum::<u64>(), held);
    let melt = inbox.melt_to_node(&trusted).await.unwrap();
    assert!(
        melt.sats + melt.fee_sats <= held && melt.sats >= held - 2,
        "{melt:?} of {held}"
    );
    assert_eq!(inbox.last_melt(&format!("{trusted}/")), Some(melt.clone()));
    let left = inbox.balance(&trusted).await.unwrap();
    assert!(left <= 2, "{left}");
    // What's left can't cover a melt and its reserve.
    let e = inbox.melt_to_node(&trusted).await.unwrap_err();
    assert!(
        e.contains("don't cover") || e.contains("holds no sats"),
        "{e}"
    );
    assert!(inbox.last_melt(&trusted).unwrap().error.is_some());

    // At the threshold, a payment melts the batch by itself.
    m.controls.set_sat_melt_at_sats(Some(price)).unwrap();
    let (_, q4) = post(&quote_url, json!({ "amount_tih": TIH })).await;
    let pay4 = sats(&trusted, price).await;
    let (code, v) = post(
        &pay_url,
        json!({ "quote": q4["quote"], "mint": trusted, "proofs": pay4 }),
    )
    .await;
    assert_eq!(code, 200, "{v}");
    let mut melted = false;
    for _ in 0..100 {
        if inbox.last_melt(&trusted).is_some_and(|m| m.error.is_none()) {
            melted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(melted, "{:?}", inbox.last_melt(&trusted));
    assert!(inbox.balance(&trusted).await.unwrap() <= 2);

    // The operator stops trusting the mint: its open quote takes no more.
    let (_, q5) = post(&quote_url, json!({ "amount_tih": TIH })).await;
    assert!(m.controls.remove_trusted_sat_mint(&trusted));
    let pay5 = sats(&trusted, price).await;
    let (code, v) = post(
        &pay_url,
        json!({ "quote": q5["quote"], "mint": trusted, "proofs": pay5 }),
    )
    .await;
    assert_eq!(code, 400, "{v}");
    assert!(error(&v).contains("no longer takes"), "{v}");
}

/// Without a node the mine can't melt: it says so and keeps the sats.
#[tokio::test(flavor = "multi_thread")]
async fn held_sats_need_the_mines_node_to_melt() {
    let trusted = sat_mint().await;
    let inbox = SatInbox::in_memory(&[4u8; 64]).await.unwrap();
    let proofs = sats(&trusted, 20).await;
    // Too few, then spent-looking garbage: refused.
    assert!(matches!(
        inbox.take(&trusted, proofs.clone(), 21).await,
        Err(hashu_cli::sat_mints::PayError::Short { have: 20, need: 21 })
    ));
    assert_eq!(inbox.take(&trusted, proofs.clone(), 20).await.unwrap(), 20);
    assert!(matches!(
        inbox.take(&trusted, proofs, 20).await,
        Err(hashu_cli::sat_mints::PayError::Refused(_))
    ));
    assert_eq!(inbox.held().await.unwrap().values().sum::<u64>(), 20);
    let e = inbox.melt_to_node(&trusted).await.unwrap_err();
    assert!(e.contains("no Lightning node"), "{e}");
    assert_eq!(inbox.melt_due(1).await, 0);
    assert_eq!(inbox.balance(&trusted).await.unwrap(), 20);
    // A mint that doesn't answer: nothing taken.
    assert!(matches!(
        inbox.take("http://127.0.0.1:9", vec![], 0).await,
        Err(hashu_cli::sat_mints::PayError::Mint(_))
            | Err(hashu_cli::sat_mints::PayError::Refused(_))
    ));
    // With a node, the due batch melts.
    let inbox = inbox.with_node(fake_node(1));
    assert_eq!(inbox.melt_due(21).await, 0);
    assert_eq!(inbox.melt_due(20).await, 1);
    assert!(inbox.balance(&trusted).await.unwrap() <= 2);
}
