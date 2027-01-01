//! Epoch-dated issuance end to end (#126).
//!
//! A real cdk mint over HTTP with epochs on (the chain clock is set by
//! hand), a fake Lightning rail and a stock cdk wallet. Vouchers sold in
//! epoch 10 expire when epoch 11 starts; the wallet converts them with the
//! `epoch` melt and has the outputs signed with the new epoch's key. A
//! forward conversion dates vouchers to an epoch that has not started, and
//! the mint refuses them until it does.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use cdk::amount::SplitTarget;
use cdk::mint::{MintBuilder, MintMeltLimits, UnitConfig};
use cdk::nuts::nut00::KnownMethod;
use cdk::nuts::nut00::PreMintSecrets;
use cdk::nuts::{BlindSignature, CurrencyUnit, KeySet, MeltQuoteState, PaymentMethod};
use cdk::wallet::{MeltOutcome, Wallet};
use cdk::Amount;
use cdk_fake_wallet::FakeWallet;
use hashu_core::epoch::{EpochClock, Supply};
use hashu_core::hashprice::{HashpriceOracle, HashpriceSample, SampleBuffer};
use hashu_core::redemption::{RedemptionLedger, HASHES_PER_TIH};
use hashu_mint::epoch::{build_mint, EpochConverter, Epochs, PlanInput, METHOD as EPOCH};
use hashu_mint::lightning::{add_lightning_issuance, lightning_issuer};
use hashu_mint::melt::{redemption_id_for, HashrateMelter, METHOD as HASHRATE};
use hashu_mint::payment::tih_unit;
use hashu_mint::pricing::MsatPerPihFromHashprice;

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

const SEED: [u8; 32] = [5u8; 32];

fn denoms() -> Vec<u64> {
    (0..41).map(|i| 1u64 << i).collect()
}

fn tip_in(epoch: u64) -> EpochClock {
    EpochClock::new(epoch * 2016 + 100)
}

struct Harness {
    ledger: Arc<RedemptionLedger>,
    mint: Arc<cdk::Mint>,
    keys: Arc<cdk_sqlite::MintSqliteDatabase>,
    epochs: Arc<Epochs>,
    url: String,
    http: reqwest::Client,
    _server: tokio::task::JoinHandle<()>,
}

async fn harness() -> Harness {
    let ledger = Arc::new(RedemptionLedger::new());
    let epochs = Arc::new(Epochs::open(&SEED, denoms(), None).unwrap());
    epochs.set_clock(tip_in(10));
    epochs.set_plan_inputs(Arc::new(|| PlanInput {
        supply: vec![Supply {
            ths: 1.0,
            hours_left: None,
        }],
        carried_tih: 0.0,
        horizon_hours: 168.0 + 3.0 * 336.0,
    }));
    let mut b = MintBuilder::new(Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()));
    b.configure_unit(
        tih_unit(),
        UnitConfig {
            amounts: denoms(),
            input_fee_ppk: 0,
        },
    )
    .unwrap();
    b.add_payment_processor(
        tih_unit(),
        PaymentMethod::Custom(HASHRATE.into()),
        MintMeltLimits::new(1, 1 << 20),
        Arc::new(HashrateMelter::new(ledger.clone()).with_min_tih(1)),
    )
    .await
    .unwrap();
    b.add_payment_processor(
        tih_unit(),
        PaymentMethod::Custom(EPOCH.into()),
        MintMeltLimits::new(1, 1 << 20),
        Arc::new(EpochConverter::new(epochs.clone())),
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
        MintMeltLimits::new(1, 1 << 20),
    )
    .await
    .unwrap();
    let keys = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    // As `hashu mint run --epochs` builds it: the signatory also signs
    // change on past epochs' keysets.
    let units = [(tih_unit(), (0, denoms()))].into_iter().collect();
    let mint = Arc::new(
        build_mint(b, keys.clone(), &SEED, units, epochs.clone())
            .await
            .unwrap(),
    );
    mint.start().await.unwrap();

    let app = cdk_axum::create_mint_router(mint.clone(), vec![HASHRATE.into(), EPOCH.into()])
        .await
        .unwrap()
        .merge(hashu_cli::epochs::router(epochs.clone(), mint.clone()))
        .layer(axum::middleware::from_fn_with_state(
            hashu_cli::epochs::Guard {
                epochs: epochs.clone(),
                mint: mint.clone(),
            },
            hashu_cli::epochs::guard,
        ))
        .layer(axum::middleware::from_fn_with_state(
            epochs.clone(),
            hashu_cli::epochs::list_future_keysets,
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Harness {
        ledger,
        mint,
        keys,
        epochs,
        url,
        http: reqwest::Client::new(),
        _server: server,
    }
}

impl Harness {
    async fn sync(&self) {
        self.epochs
            .sync(&self.mint, self.keys.as_ref())
            .await
            .unwrap();
    }

    fn active(&self) -> cdk::nuts::Id {
        self.mint
            .keysets()
            .keysets
            .into_iter()
            .find(|k| k.unit == tih_unit() && k.active)
            .unwrap()
            .id
    }

    async fn wallet(&self) -> Wallet {
        Wallet::new(
            &self.url,
            CurrencyUnit::Custom("tih".into()),
            Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap()),
            std::array::from_fn(|_| rand::random()),
            None,
        )
        .unwrap()
    }

    async fn get(&self, path: &str) -> serde_json::Value {
        let r = self
            .http
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "GET {path}: {}", r.status());
        r.json().await.unwrap()
    }

    /// Convert `amount` of the wallet's TiH to `epoch` ("auto" or a
    /// number). Returns the epoch it went to and the signed proofs.
    async fn convert(
        &self,
        wallet: &Wallet,
        epoch: serde_json::Value,
        amount: u64,
    ) -> (u64, cdk::nuts::Proofs) {
        let request = serde_json::json!({ "epoch": epoch, "amount_tih": amount }).to_string();
        let quote = wallet
            .melt_quote(PaymentMethod::Custom(EPOCH.into()), request, None, None)
            .await
            .unwrap();
        // Send the melt, then ask for its state. Never ask while the
        // confirm is still running: the status check resumes the wallet's
        // half-done melt saga as if it were stale, releases the quote and
        // unreserves the proofs, so the melt never reaches the mine (quote
        // left UNPAID, the CI hang). The confirm runs on its own task, as
        // dropping it mid-request cancelled the melt on a loaded runner;
        // prefer-async returns once the mine has the request, without
        // waiting on a socket notice the wallet can miss.
        let (w, id) = (wallet.clone(), quote.id.clone());
        let confirm = tokio::spawn(async move {
            let prepared = w.prepare_melt(&id, HashMap::new()).await?;
            prepared.confirm_prefer_async().await.map(|_| ())
        });
        step("confirm conversion", confirm).await.unwrap().unwrap();
        let mut state = MeltQuoteState::Unknown;
        for _ in 0..250 {
            state = step(
                "check conversion",
                wallet.check_melt_quote_status(&quote.id),
            )
            .await
            .unwrap()
            .state;
            if state == MeltQuoteState::Paid {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if state != MeltQuoteState::Paid {
            let q: Vec<_> = self
                .mint
                .melt_quotes()
                .await
                .unwrap()
                .into_iter()
                .map(|q| (q.id.to_string(), q.state))
                .collect();
            panic!("wallet sees {state}, mint has {q:?}, quote {}", quote.id);
        }
        let conv = self
            .get(&format!("/v1/hashu/epochs/convert/{}", quote.id))
            .await;
        let target = conv["epoch"].as_u64().unwrap();
        let keys = self.get(&format!("/v1/hashu/epochs/{target}/keys")).await;
        let keyset: KeySet = serde_json::from_value(keys["keysets"][0].clone()).unwrap();
        assert_eq!(keyset.id.to_string(), conv["keyset_id"].as_str().unwrap());
        let premint = PreMintSecrets::random(
            keyset.id,
            Amount::from(amount),
            &SplitTarget::default(),
            &(0, denoms()).into(),
        )
        .unwrap();
        let r = self
            .http
            .post(format!("{}/v1/hashu/epochs/convert/{}", self.url, quote.id))
            .json(&serde_json::json!({ "outputs": premint.blinded_messages() }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "sign: {}", r.text().await.unwrap());
        let body: serde_json::Value = r.json().await.unwrap();
        let sigs: Vec<BlindSignature> = serde_json::from_value(body["signatures"].clone()).unwrap();
        let proofs =
            cdk::dhke::construct_proofs(sigs, premint.rs(), premint.secrets(), &keyset.keys)
                .unwrap();
        (target, proofs)
    }
}

/// Longest any one wallet call may take before the test fails: a stuck
/// call used to hang the CI job for most of an hour.
const STEP: Duration = Duration::from_secs(30);

/// Await `fut`, failing the test if it takes longer than [`STEP`].
async fn step<F: std::future::Future>(what: &str, fut: F) -> F::Output {
    tokio::time::timeout(STEP, fut)
        .await
        .unwrap_or_else(|_| panic!("{what} took over {STEP:?}"))
}

async fn buy(wallet: &Wallet, tih: u64) -> cdk::nuts::Proofs {
    let quote = wallet
        .mint_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(Amount::from(tih)),
            None,
            None,
        )
        .await
        .unwrap();
    for _ in 0..50 {
        // Check first, as the checkout page does: the fake node can report
        // the payment before the mint has stored the quote.
        let _ = step(
            "check mint quote",
            wallet.check_mint_quote_status(&quote.id),
        )
        .await;
        if let Ok(p) = step("mint", wallet.mint(&quote.id, SplitTarget::default(), None)).await {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("mint quote never paid")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vouchers_follow_the_epochs() {
    let h = harness().await;

    // Sold before epochs were on: perpetual.
    let early = h.wallet().await;
    let perpetual = buy(&early, 1024).await;
    let perpetual_keyset = perpetual[0].keyset_id;

    // Epochs on: live issuance is dated to the current epoch.
    h.sync().await;
    let k10 = h.active();
    assert_ne!(k10, perpetual_keyset);
    let index = h.get("/v1/hashu/epochs").await;
    assert_eq!(index["epoch"], 10);
    assert_eq!(index["epochs"][0]["keyset_id"], k10.to_string());
    assert_eq!(
        index["keysets"][perpetual_keyset.to_string()]["perpetual"],
        true
    );
    assert_eq!(index["keysets"][k10.to_string()]["epoch"], 10);

    let wallet = h.wallet().await;
    let dated = buy(&wallet, 2048).await;
    assert!(dated.iter().all(|p| p.keyset_id == k10));

    // Epoch 11: a new keyset; epoch 10's vouchers have expired but stay
    // valid, and convert to the current epoch, which has room.
    h.epochs.set_clock(tip_in(11));
    h.sync().await;
    let k11 = h.active();
    assert_ne!(k11, k10);
    h.mint.verify_proofs(dated.clone()).await.unwrap();
    wallet
        .keysets(cdk::wallet::types::KeysetLoadPolicy::Refresh)
        .await
        .unwrap();
    let (epoch, converted) = h.convert(&wallet, "auto".into(), 2048).await;
    assert_eq!(epoch, 11);
    assert!(converted.iter().all(|p| p.keyset_id == k11));
    h.mint.verify_proofs(converted.clone()).await.unwrap();
    assert_eq!(u64::from(wallet.total_balance().await.unwrap()), 0);

    // Perpetual vouchers are still good.
    h.mint.verify_proofs(perpetual).await.unwrap();

    // Selling a later epoch separately: date 1,024 TiH to epoch 13.
    let wallet2 = h.wallet().await;
    wallet2
        .receive_proofs(converted, Default::default(), None, None)
        .await
        .unwrap();
    let (epoch, forward) = h.convert(&wallet2, 13.into(), 1024).await;
    assert_eq!(epoch, 13);
    assert_eq!(u64::from(wallet2.total_balance().await.unwrap()), 1024);
    // Not spendable until epoch 13 starts...
    assert!(h.mint.verify_proofs(forward.clone()).await.is_err());
    let index = h.get("/v1/hashu/epochs").await;
    let e13 = &index["epochs"][2];
    assert_eq!(e13["epoch"], 13);
    assert_eq!(e13["owed_tih"], 1024);
    // ...and then they are.
    h.epochs.set_clock(tip_in(13));
    h.sync().await;
    h.mint.verify_proofs(forward).await.unwrap();

    // Buying a later epoch directly over Lightning: epoch 15.
    let url = |p: &str| format!("{}{p}", h.url);
    let refused = h
        .http
        .post(url("/v1/hashu/epochs/13/mint/quote/bolt11"))
        .json(&serde_json::json!({ "amount": 2048, "unit": "tih" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        409,
        "the current epoch sells through the live stock"
    );
    let quote: serde_json::Value = h
        .http
        .post(url("/v1/hashu/epochs/15/mint/quote/bolt11"))
        .json(&serde_json::json!({ "amount": 2048, "unit": "tih" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let qid = quote["quote"].as_str().unwrap().to_string();
    assert_eq!(quote["epoch"], 15);
    let k15 = h.epochs.keyset_for(15).unwrap();
    assert_eq!(quote["keyset_id"], k15.id.to_string());
    // The fake node pays it shortly.
    let mut paid = false;
    for _ in 0..50 {
        let q = h.get(&format!("/v1/mint/quote/bolt11/{qid}")).await;
        if q["state"] == "PAID" {
            paid = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(paid, "future-epoch quote never paid");
    // Reserved in epoch 15.
    let index = h.get("/v1/hashu/epochs").await;
    assert_eq!(index["epochs"][2]["epoch"], 15);
    assert_eq!(index["epochs"][2]["owed_tih"], 2048);
    // The standard mint endpoint refuses it, so it can't take the live keyset.
    let live = PreMintSecrets::random(
        h.active(),
        Amount::from(2048),
        &SplitTarget::default(),
        &(0, denoms()).into(),
    )
    .unwrap();
    let r = h
        .http
        .post(url("/v1/mint/bolt11"))
        .json(&serde_json::json!({ "quote": qid, "outputs": live.blinded_messages() }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    // Issued with epoch 15's keyset instead.
    let premint = PreMintSecrets::random(
        k15.id,
        Amount::from(2048),
        &SplitTarget::default(),
        &(0, denoms()).into(),
    )
    .unwrap();
    let r = h
        .http
        .post(url(&format!("/v1/hashu/epochs/mint/{qid}")))
        .json(&serde_json::json!({ "outputs": premint.blinded_messages() }))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let body: serde_json::Value = r.json().await.unwrap();
    let sigs: Vec<BlindSignature> = serde_json::from_value(body["signatures"].clone()).unwrap();
    let keys = hashu_mint::epoch::public_keyset(&k15, None).keys;
    let bought = cdk::dhke::construct_proofs(sigs, premint.rs(), premint.secrets(), &keys).unwrap();
    let q = h.get(&format!("/v1/mint/quote/bolt11/{qid}")).await;
    assert_eq!(q["state"], "ISSUED");
    assert!(h.mint.verify_proofs(bought.clone()).await.is_err());
    // Epoch 15's keyset is listed as inactive, with its keys, but a stock
    // Cashu wallet still can't take the vouchers before epoch 15: receiving
    // swaps them, and the mint refuses. Nothing is lost.
    let listed = h.get("/v1/keysets").await;
    let k = listed["keysets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["id"] == k15.id.to_string().as_str())
        .expect("future epoch keyset listed");
    assert_eq!(k["active"], false);
    h.get(&format!("/v1/keys/{}", k15.id)).await;
    // Web wallets on another origin can read all of it.
    for path in [
        "/v1/keysets".to_string(),
        format!("/v1/keys/{}", k15.id),
        "/v1/hashu/epochs".to_string(),
    ] {
        let r = h.http.get(url(&path)).send().await.unwrap();
        assert_eq!(
            r.headers()["access-control-allow-origin"],
            "*",
            "CORS on {path}"
        );
    }
    let pre = h
        .http
        .request(
            reqwest::Method::OPTIONS,
            url("/v1/hashu/epochs/15/mint/quote/bolt11"),
        )
        .send()
        .await
        .unwrap();
    assert!(pre.status().is_success(), "preflight: {}", pre.status());
    assert_eq!(pre.headers()["access-control-allow-origin"], "*");
    let stock = h.wallet().await;
    let refused = stock
        .receive_proofs(bought.clone(), Default::default(), None, None)
        .await;
    eprintln!("stock wallet receiving a future-epoch voucher: {refused:?}");
    assert!(refused.is_err());
    assert_eq!(u64::from(stock.total_balance().await.unwrap()), 0);
    // The refusal says when, in an error wallets show as it is: an input
    // error (11xxx), not a keyset one (12xxx), which cashu-ts wallets read
    // as stale keysets and replace with their own message.
    let outputs = PreMintSecrets::random(
        h.active(),
        Amount::from(2048),
        &SplitTarget::default(),
        &(0, denoms()).into(),
    )
    .unwrap();
    for (path, body) in [
        (
            "/v1/swap",
            serde_json::json!({ "inputs": bought, "outputs": outputs.blinded_messages() }),
        ),
        (
            "/v1/melt/hashrate",
            serde_json::json!({ "quote": "00000000-0000-0000-0000-000000000000", "inputs": bought }),
        ),
    ] {
        let r = h.http.post(url(path)).json(&body).send().await.unwrap();
        assert_eq!(r.status(), 400, "{path}");
        assert_eq!(r.headers()["access-control-allow-origin"], "*", "{path}");
        let e: serde_json::Value = r.json().await.unwrap();
        assert_eq!(
            e["code"],
            hashu_cli::epochs::FUTURE_EPOCH_CODE,
            "{path}: {e}"
        );
        let detail = e["detail"].as_str().unwrap();
        assert!(
            detail
                .starts_with("These hashes are dated to epoch 15, which starts at block 30,240 ("),
            "{path}: {detail}"
        );
        assert!(
            detail.ends_with("Keep the token and receive it then."),
            "{detail}"
        );
    }
    // Paying a redemption request with them gets the same plain refusal,
    // and spends nothing.
    let checkout = {
        let ledger = Arc::new(RedemptionLedger::new());
        let meter = Arc::new(hashu_proxy::meter::HashrateMeter::new(
            Arc::new(hashu_proxy::ProxyMetrics::default()),
            ledger.clone(),
            Duration::from_secs(60),
        ));
        let state = Arc::new(
            hashu_cli::checkout::CheckoutState::new(
                h.url.clone(),
                h.url.clone(),
                Arc::new(hashu_cli::operator::MintControls::new(0)),
                None,
                None,
                vec![],
                1,
                1 << 20,
                ledger,
                h.mint.clone(),
                meter,
                Arc::new(hashu_cli::orders::OrderBook::new()),
            )
            .with_epochs(Some(h.epochs.clone())),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = hashu_cli::checkout::router(state);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    };
    let created: serde_json::Value = h
        .http
        .post(format!("{checkout}/checkout/api/redeem-request"))
        .json(&serde_json::json!({ "pool_url": "stratum+tcp://pool.example:3333", "worker_name": "w", "amount_tih": 2048 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap();
    let r = h
        .http
        .post(format!("{checkout}/checkout/api/redeem-request/{id}/pay"))
        .json(&serde_json::json!({ "id": id, "unit": "tih", "proofs": bought }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let e: serde_json::Value = r.json().await.unwrap();
    assert_eq!(e["code"], hashu_cli::epochs::FUTURE_EPOCH_CODE, "{e}");
    assert!(e["error"]
        .as_str()
        .unwrap()
        .starts_with("These hashes are dated to epoch 15"));
    // Current-epoch inputs pass the guard to cdk as before.
    let spendable = buy(&h.wallet().await, 1024).await;
    let ok = h
        .http
        .post(url("/v1/swap"))
        .json(&serde_json::json!({
            "inputs": spendable,
            "outputs": PreMintSecrets::random(
                h.active(),
                Amount::from(1024),
                &SplitTarget::default(),
                &(0, denoms()).into(),
            )
            .unwrap()
            .blinded_messages(),
        }))
        .send()
        .await
        .unwrap();
    assert!(ok.status().is_success(), "{}", ok.text().await.unwrap());

    // Before epoch 15 the vouchers can still change hands: a swap whose
    // inputs and outputs all name epoch 15's keyset is signed by the mine
    // itself, and stays in epoch 15.
    let swap15 = |inputs: &cdk::nuts::Proofs, outputs: &PreMintSecrets| {
        h.http.post(url("/v1/swap")).json(&serde_json::json!({
            "inputs": inputs,
            "outputs": outputs.blinded_messages(),
        }))
    };
    let in15 = |tih: u64| {
        PreMintSecrets::random(
            k15.id,
            Amount::from(tih),
            &SplitTarget::default(),
            &(0, denoms()).into(),
        )
        .unwrap()
    };
    let out = in15(2048);
    let r = swap15(&bought, &out).send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    assert_eq!(r.headers()["access-control-allow-origin"], "*");
    let sigs: Vec<BlindSignature> =
        serde_json::from_value(r.json::<serde_json::Value>().await.unwrap()["signatures"].clone())
            .unwrap();
    assert!(sigs.iter().all(|s| s.keyset_id == k15.id));
    let moved = cdk::dhke::construct_proofs(sigs, out.rs(), out.secrets(), &keys).unwrap();
    // The old vouchers are spent: again, and to anyone, they are refused,
    // and NUT-07 says so.
    let again = swap15(&bought, &in15(2048)).send().await.unwrap();
    assert_eq!(again.status(), 400);
    let e: serde_json::Value = again.json().await.unwrap();
    assert_eq!(e["code"], 11001, "{e}");
    let ys: Vec<String> = bought.iter().map(|p| p.y().unwrap().to_hex()).collect();
    let states: serde_json::Value = h
        .http
        .post(url("/v1/checkstate"))
        .json(&serde_json::json!({ "Ys": ys }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        states["states"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["state"] == "SPENT"),
        "{states}"
    );
    // NUT-09 gives the new signatures back to a wallet restoring its seed.
    let restored: serde_json::Value = h
        .http
        .post(url("/v1/restore"))
        .json(&serde_json::json!({ "outputs": out.blinded_messages() }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        restored["signatures"].as_array().unwrap().len(),
        out.blinded_messages().len(),
        "{restored}"
    );
    // A forged voucher, an unbalanced swap and outputs already signed are
    // refused like cdk refuses them.
    let mut forged = moved.clone();
    forged[0].c = cdk::nuts::SecretKey::generate().public_key();
    for (what, r) in [
        ("forged", swap15(&forged, &in15(2048))),
        ("unbalanced", swap15(&moved, &in15(4096))),
        ("signed outputs", swap15(&moved, &out)),
    ] {
        let r = r.send().await.unwrap();
        assert_eq!(r.status(), 400, "{what}");
        if what == "signed outputs" {
            let e: serde_json::Value = r.json().await.unwrap();
            assert_eq!(e["code"], 11005, "{e}");
        }
    }
    // Those refusals were all-or-nothing: the inputs of the swap refused
    // for its outputs were not left spent.
    let state_of = |proofs: &cdk::nuts::Proofs| {
        let ys: Vec<String> = proofs.iter().map(|p| p.y().unwrap().to_hex()).collect();
        let req = h
            .http
            .post(url("/v1/checkstate"))
            .json(&serde_json::json!({ "Ys": ys }));
        async move {
            let v: serde_json::Value = req.send().await.unwrap().json().await.unwrap();
            v["states"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["state"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    assert!(state_of(&moved).await.iter().all(|s| s == "UNSPENT"));
    // Two swaps of the same vouchers at once: one is signed, the other is
    // refused, and the vouchers end up spent once.
    let outs = [in15(2048), in15(2048)];
    let racers = outs.iter().map(|o| swap15(&moved, o).send());
    let mut winner = None;
    for (out, r) in outs.iter().zip(futures::future::join_all(racers).await) {
        let r = r.unwrap();
        if r.status().is_success() {
            assert!(winner.is_none(), "the same vouchers were swapped twice");
            let sigs: Vec<BlindSignature> = serde_json::from_value(
                r.json::<serde_json::Value>().await.unwrap()["signatures"].clone(),
            )
            .unwrap();
            winner =
                Some(cdk::dhke::construct_proofs(sigs, out.rs(), out.secrets(), &keys).unwrap());
        } else {
            let e: serde_json::Value = r.json().await.unwrap();
            assert!([11001, 11002].contains(&e["code"].as_u64().unwrap()), "{e}");
        }
    }
    assert!(state_of(&moved).await.iter().all(|s| s == "SPENT"));
    let moved = winner.expect("neither swap was signed");
    // Inputs that name epoch 15's keyset but aren't proofs at all.
    let r = h
        .http
        .post(url("/v1/swap"))
        .json(&serde_json::json!({
            "inputs": [{ "id": k15.id.to_string(), "amount": "lots" }],
            "outputs": in15(1024).blinded_messages(),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let e: serde_json::Value = r.json().await.unwrap();
    assert_eq!(e["code"], 10000, "{e}");
    // Spending conditions hold inside a future epoch too: a voucher locked
    // to a key (NUT-11) needs that key's signature.
    let key = cdk::nuts::SecretKey::generate();
    let locked_out = PreMintSecrets::with_conditions(
        k15.id,
        Amount::from(2048),
        &SplitTarget::default(),
        &cdk::nuts::SpendingConditions::new_p2pk(key.public_key(), None),
        &(0, denoms()).into(),
    )
    .unwrap();
    let r = swap15(&moved, &locked_out).send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let sigs: Vec<BlindSignature> =
        serde_json::from_value(r.json::<serde_json::Value>().await.unwrap()["signatures"].clone())
            .unwrap();
    let locked =
        cdk::dhke::construct_proofs(sigs, locked_out.rs(), locked_out.secrets(), &keys).unwrap();
    let r = swap15(&locked, &in15(2048)).send().await.unwrap();
    assert_eq!(r.status(), 400, "unsigned P2PK input");
    let mut signed = locked.clone();
    for p in signed.iter_mut() {
        p.sign_p2pk(key.clone()).unwrap();
    }
    let unlocked_out = in15(2048);
    let r = swap15(&signed, &unlocked_out).send().await.unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let sigs: Vec<BlindSignature> =
        serde_json::from_value(r.json::<serde_json::Value>().await.unwrap()["signatures"].clone())
            .unwrap();
    let held = cdk::dhke::construct_proofs(sigs, unlocked_out.rs(), unlocked_out.secrets(), &keys)
        .unwrap();

    h.epochs.set_clock(tip_in(15));
    h.sync().await;
    h.mint.verify_proofs(held.clone()).await.unwrap();
    // From epoch 15 on they are ordinary TiH to any wallet, and what was
    // spent before stays spent.
    stock
        .keysets(cdk::wallet::types::KeysetLoadPolicy::Refresh)
        .await
        .unwrap();
    assert!(stock
        .receive_proofs(bought, Default::default(), None, None)
        .await
        .is_err());
    stock
        .receive_proofs(held, Default::default(), None, None)
        .await
        .unwrap();
    assert_eq!(u64::from(stock.total_balance().await.unwrap()), 2048);
}

/// What the future-epoch endpoints refuse, and the background task that
/// follows the chain and drops reservations whose quotes expired unpaid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn future_epoch_purchases_refuse_what_they_cant_sell() {
    let h = harness().await;
    // Epoch 13 now: 15 is within the horizon.
    h.epochs.set_clock(tip_in(13));
    h.sync().await;
    let url = |p: &str| format!("{}{p}", h.url);
    let post = |path: String, body: serde_json::Value| {
        let http = h.http.clone();
        async move {
            let r = http.post(path).json(&body).send().await.unwrap();
            let status = r.status().as_u16();
            (status, r.text().await.unwrap())
        }
    };
    let quote = |b: serde_json::Value| post(url("/v1/hashu/epochs/15/mint/quote/bolt11"), b);

    let (s, e) = quote(serde_json::json!({ "unit": "tih" })).await;
    assert_eq!(
        (s, e.contains("amount (TiH) is required")),
        (400, true),
        "{e}"
    );
    let (s, e) = quote(serde_json::json!({
        "amount": 1024, "unit": "tih", "pubkey": "02".to_string() + &"11".repeat(32)
    }))
    .await;
    assert_eq!((s, e.contains("NUT-20")), (400, true), "{e}");
    let (s, e) = quote(serde_json::json!({ "amount": 1024 })).await;
    assert_eq!(
        (s, e.contains("bad bolt11 quote request")),
        (400, true),
        "{e}"
    );
    // A method the mint doesn't sell through.
    let (s, _) = post(
        url("/v1/hashu/epochs/15/mint/quote/nope"),
        serde_json::json!({ "amount": 1024, "unit": "tih" }),
    )
    .await;
    assert_eq!(s, 400);

    // Issuing: unknown purchase, a quote id that isn't one, unpaid, and
    // outputs that don't add up to what was paid.
    let none = serde_json::json!({ "outputs": [] });
    let (s, _) = post(url("/v1/hashu/epochs/mint/nobody"), none.clone()).await;
    assert_eq!(s, 404);
    h.epochs
        .reserve_purchase("not-a-quote", 15, 1024, u64::MAX)
        .unwrap();
    let (s, e) = post(url("/v1/hashu/epochs/mint/not-a-quote"), none.clone()).await;
    assert_eq!((s, e.contains("bad quote id")), (400, true), "{e}");
    h.epochs.drop_purchase("not-a-quote");

    let (s, body) = quote(serde_json::json!({ "amount": 2048, "unit": "tih" })).await;
    assert_eq!(s, 200, "{body}");
    let qid = serde_json::from_str::<serde_json::Value>(&body).unwrap()["quote"]
        .as_str()
        .unwrap()
        .to_string();
    // The standard mint endpoint won't issue it, alone or in a batch.
    for body in [
        serde_json::json!({ "quote": qid, "outputs": [] }),
        serde_json::json!({ "quotes": [{ "quote": qid }], "outputs": [] }),
    ] {
        let (s, e) = post(url("/v1/mint/bolt11"), body).await;
        assert_eq!((s, e.contains("buys a future epoch")), (400, true), "{e}");
    }
    // A spend too large to read is refused before it reaches cdk.
    let r = h
        .http
        .post(url("/v1/swap"))
        .header("content-type", "application/json")
        .body(vec![b' '; (1 << 20) + 1])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);
    let k15 = h.epochs.keyset_for(15).unwrap();
    let outputs = |tih: u64| {
        PreMintSecrets::random(
            k15.id,
            Amount::from(tih),
            &SplitTarget::default(),
            &(0, denoms()).into(),
        )
        .unwrap()
    };
    let mut paid = false;
    for _ in 0..50 {
        let q = h.get(&format!("/v1/mint/quote/bolt11/{qid}")).await;
        if q["state"] == "PAID" {
            paid = true;
            break;
        }
        // Before the fake node pays, issuing is refused as unpaid.
        let (s, e) = post(
            url(&format!("/v1/hashu/epochs/mint/{qid}")),
            serde_json::json!({ "outputs": outputs(2048).blinded_messages() }),
        )
        .await;
        if s == 409 {
            assert!(e.contains("not paid yet"), "{e}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(paid, "future-epoch quote never paid");
    let short = outputs(1024);
    let (s, e) = post(
        url(&format!("/v1/hashu/epochs/mint/{qid}")),
        serde_json::json!({ "outputs": short.blinded_messages() }),
    )
    .await;
    if s != 200 {
        // Unless the loop above already issued it.
        assert_eq!((s, e.contains("add up to 1024 TiH")), (400, true), "{e}");
        // The right outputs are signed, and asking again (a retry after a
        // lost answer) gives the same signatures back.
        let full = outputs(2048);
        let sign = || {
            post(
                url(&format!("/v1/hashu/epochs/mint/{qid}")),
                serde_json::json!({ "outputs": full.blinded_messages() }),
            )
        };
        let (s, first) = sign().await;
        assert_eq!(s, 200, "{first}");
        let (s, again) = sign().await;
        assert_eq!(s, 200, "{again}");
        assert_eq!(first, again);
        // Other outputs for an issued quote are refused.
        let (s, e) = post(
            url(&format!("/v1/hashu/epochs/mint/{qid}")),
            serde_json::json!({ "outputs": outputs(2048).blinded_messages() }),
        )
        .await;
        assert_eq!((s, e.contains("already issued")), (400, true), "{e}");
    }

    // The chain follower: a reservation whose quote expired unpaid goes,
    // one with a live quote stays.
    h.epochs.reserve_purchase("expired", 14, 1024, 1).unwrap();
    let (tx, rx) = tokio::sync::watch::channel(Some(tip_in(13)));
    let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = ticks.clone();
    let follower = tokio::spawn(hashu_cli::epochs::run(
        h.epochs.clone(),
        h.mint.clone(),
        h.keys.clone(),
        rx,
        Arc::new(move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }),
        Arc::new(|| {}),
    ));
    for _ in 0..50 {
        if h.epochs.purchase("expired").is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(h.epochs.purchase("expired").is_none());
    assert!(h.epochs.purchase(&qid).is_some());
    assert!(ticks.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    // A new reading wakes it at once.
    tx.send(Some(tip_in(13))).unwrap();
    for _ in 0..50 {
        if ticks.load(std::sync::atomic::Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ticks.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    follower.abort();
}

/// What the epoch routes answer for epochs and quotes they can't serve.
#[tokio::test]
async fn epoch_routes_refuse_unknown_epochs_and_quotes() {
    let h = harness().await;
    h.sync().await;
    let status = |path: String| {
        let http = h.http.clone();
        let url = format!("{}{path}", h.url);
        async move {
            let r = http.get(url).send().await.unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    // Past the horizon, and an epoch that never had a keyset.
    let (s, e) = status("/v1/hashu/epochs/99999/keys".into()).await;
    assert_eq!((s, e.contains("beyond the horizon")), (404, true), "{e}");
    let (s, e) = status("/v1/hashu/epochs/1/keys".into()).await;
    assert_eq!((s, e.contains("no keyset")), (404, true), "{e}");

    // A conversion quote that is unknown, or not yet melted.
    let (s, _) = status("/v1/hashu/epochs/convert/nobody".into()).await;
    assert_eq!(s, 404);
    let wallet = h.wallet().await;
    let request = serde_json::json!({ "epoch": "auto", "amount_tih": 1024 }).to_string();
    let quote = wallet
        .melt_quote(PaymentMethod::Custom(EPOCH.into()), request, None, None)
        .await
        .unwrap();
    let (s, e) = status(format!("/v1/hashu/epochs/convert/{}", quote.id)).await;
    assert_eq!((s, e.contains("melt the quote first")), (409, true), "{e}");
    let r = h
        .http
        .post(format!("{}/v1/hashu/epochs/convert/{}", h.url, quote.id))
        .json(&serde_json::json!({ "outputs": [] }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 409);

    // A bolt11 melt quote is no conversion.
    let (s, _) = status(format!("/v1/hashu/epochs/convert/{}", "0".repeat(8))).await;
    assert_eq!(s, 404);

    // Converted and signed: other outputs are refused.
    buy(&wallet, 1024).await;
    h.convert(&wallet, serde_json::json!("auto"), 1024).await;
    let done = h
        .mint
        .melt_quotes()
        .await
        .unwrap()
        .into_iter()
        .find(|q| q.state == MeltQuoteState::Paid)
        .unwrap();
    let r = h
        .http
        .post(format!("{}/v1/hashu/epochs/convert/{}", h.url, done.id))
        .json(&serde_json::json!({ "outputs": [] }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    assert!(r.text().await.unwrap().contains("other outputs"));
}

/// A redemption open when the next epoch starts doesn't hold the keyset
/// back: the mine rotates on schedule, sells the new epoch at once, and
/// the redemption keeps mining. Its change comes back on the keyset its
/// blanks named (the wallet unblinds it with that keyset's keys), and
/// converts 1:1 into the current epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epochs_switch_on_schedule_while_a_redemption_is_open() {
    let h = harness().await;
    h.sync().await;
    let k10 = h.active();
    let wallet = h.wallet().await;
    let bought = buy(&wallet, 10).await;
    assert!(bought.iter().all(|p| p.keyset_id == k10));

    // Redeem all 10 TiH; the stock cdk wallet sends blanks on epoch 10.
    let request = serde_json::json!({
        "pool_url": "stratum+tcp://pool.example:3333",
        "worker_name": "bob.rig1",
        "amount_tih": 10,
    })
    .to_string();
    let rid = redemption_id_for(&request);
    let quote = wallet
        .melt_quote(PaymentMethod::Custom(HASHRATE.into()), request, None, None)
        .await
        .unwrap();
    let prepared = wallet
        .prepare_melt(&quote.id, HashMap::new())
        .await
        .unwrap();
    assert!(matches!(
        step("confirm redemption", prepared.confirm_prefer_async())
            .await
            .unwrap(),
        MeltOutcome::Pending(_)
    ));
    let mut open = false;
    for _ in 0..100 {
        if h.ledger.get(&rid).is_some() {
            open = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(open, "redemption never opened");
    let share = |tih: u128| (HASHES_PER_TIH * tih) as f64 / (1u64 << 32) as f64;
    h.ledger.credit_share(&rid, share(2)).unwrap();

    // Epoch 11 starts with the redemption still pending: the mine rotates
    // at once.
    h.epochs.set_clock(tip_in(11));
    h.sync().await;
    let k11 = h.active();
    assert_eq!(k11, h.epochs.keyset_for(11).unwrap().id);
    let index = h.get("/v1/hashu/epochs").await;
    assert_eq!(index["epoch"], 11);
    // New buys are the new epoch's, and epoch 12 is listed ahead of time.
    let other = h.wallet().await;
    assert!(buy(&other, 4).await.iter().all(|p| p.keyset_id == k11));
    let keysets = h.get("/v1/keysets").await;
    let listed: Vec<String> = keysets["keysets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["id"].as_str().unwrap().to_string())
        .collect();
    let k12 = h.epochs.keyset_for(12).unwrap().id.to_string();
    assert!(listed.contains(&k12), "epoch 12 listed: {listed:?}");

    // The redemption keeps mining in epoch 11, then settles.
    h.ledger.credit_share(&rid, share(3)).unwrap();
    let s = h.ledger.settle(&rid).unwrap();
    assert_eq!((s.spent_tih, s.change_tih), (5, 5));
    let mut state = MeltQuoteState::Unknown;
    for _ in 0..3 {
        state = step(
            "check redemption",
            wallet.check_melt_quote_status(&quote.id),
        )
        .await
        .unwrap()
        .state;
        if state == MeltQuoteState::Paid {
            break;
        }
    }
    assert_eq!(state, MeltQuoteState::Paid);
    // The wallet unblinded 5 TiH of change from its epoch-10 blanks.
    assert_eq!(u64::from(wallet.total_balance().await.unwrap()), 5);
    let change = wallet.get_unspent_proofs().await.unwrap();
    assert!(change.iter().all(|p| p.keyset_id == k10));
    h.mint.verify_proofs(change).await.unwrap();

    // Expired vouchers like any other: 1:1 into the current epoch.
    wallet
        .keysets(cdk::wallet::types::KeysetLoadPolicy::Refresh)
        .await
        .unwrap();
    let (epoch, converted) = h.convert(&wallet, "auto".into(), 5).await;
    assert_eq!(epoch, 11);
    assert_eq!(
        converted.iter().map(|p| u64::from(p.amount)).sum::<u64>(),
        5
    );
    assert!(converted.iter().all(|p| p.keyset_id == k11));
    h.mint.verify_proofs(converted).await.unwrap();
}

/// A Lightning invoice paid around the switch: one asked for in epoch 10
/// but minted after epoch 11 starts gets epoch 11's vouchers, so a late
/// payer never holds hashes that ended before they were issued. The index
/// says when the current epoch stops selling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invoice_minted_after_the_switch_gets_the_new_epoch() {
    let h = harness().await;
    h.sync().await;
    let k10 = h.active();
    let v = h.get("/v1/hashu/epochs").await;
    assert_eq!(v["sales_close_at"], serde_json::Value::Null);
    assert_eq!(v["sales_closed"], false);

    // 10 blocks left in epoch 10, a day's pause: closed.
    h.epochs.set_clock(EpochClock::new(11 * 2016 - 11));
    h.epochs.set_close_hours(24.0).unwrap();
    let v = h.get("/v1/hashu/epochs").await;
    assert_eq!(v["sales_closed"], true);
    let ends = v["ends_at"].as_u64().unwrap();
    assert_eq!(v["sales_close_at"].as_u64().unwrap(), ends - 24 * 3600);

    let wallet = h.wallet().await;
    let quote = wallet
        .mint_quote(
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(Amount::from(64)),
            None,
            None,
        )
        .await
        .unwrap();
    // Epoch 11 starts before the wallet mints.
    h.epochs.set_clock(tip_in(11));
    h.sync().await;
    let k11 = h.active();
    assert_ne!(k10, k11);
    let mut proofs = None;
    for _ in 0..50 {
        let _ = step(
            "check mint quote",
            wallet.check_mint_quote_status(&quote.id),
        )
        .await;
        if let Ok(p) = step("mint", wallet.mint(&quote.id, SplitTarget::default(), None)).await {
            proofs = Some(p);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let proofs = proofs.expect("mint quote never paid");
    assert!(!proofs.is_empty());
    assert!(proofs.iter().all(|p| p.keyset_id == k11), "{proofs:?}");
    let v = h.get("/v1/hashu/epochs").await;
    assert_eq!(v["sales_closed"], false, "the new epoch sells");
}

/// Keys of keyset `id`, as a wallet reads them (NUT-01), past and future
/// epochs included.
async fn keys_of(h: &Harness, id: cdk::nuts::Id) -> cdk::nuts::Keys {
    let v = h.get(&format!("/v1/keys/{id}")).await;
    serde_json::from_value::<KeySet>(v["keysets"][0].clone())
        .unwrap()
        .keys
}

/// Swap `inputs` for `outputs` over HTTP: the new proofs, or the mine's
/// error body.
async fn swap_for(
    h: &Harness,
    inputs: &cdk::nuts::Proofs,
    outputs: &PreMintSecrets,
) -> Result<cdk::nuts::Proofs, serde_json::Value> {
    let r = h
        .http
        .post(format!("{}/v1/swap", h.url))
        .json(&serde_json::json!({ "inputs": inputs, "outputs": outputs.blinded_messages() }))
        .send()
        .await
        .unwrap();
    let ok = r.status().is_success();
    let body: serde_json::Value = r.json().await.unwrap();
    if !ok {
        return Err(body);
    }
    let sigs: Vec<BlindSignature> = serde_json::from_value(body["signatures"].clone()).unwrap();
    let keys = keys_of(h, outputs.keyset_id).await;
    Ok(cdk::dhke::construct_proofs(sigs, outputs.rs(), outputs.secrets(), &keys).unwrap())
}

/// Plain outputs of `tih` on `keyset`.
fn plain(keyset: cdk::nuts::Id, tih: u64) -> PreMintSecrets {
    PreMintSecrets::random(
        keyset,
        Amount::from(tih),
        &SplitTarget::default(),
        &(0, denoms()).into(),
    )
    .unwrap()
}

/// A locked trade's outputs (NUT-14): spendable by `buyer` with
/// `preimage`, or by `seller` once `locktime` (unix seconds) has passed.
fn trade_lock(
    keyset: cdk::nuts::Id,
    tih: u64,
    preimage: &str,
    buyer: cdk::nuts::PublicKey,
    seller: cdk::nuts::PublicKey,
    locktime: u64,
) -> PreMintSecrets {
    // Built by hand: Conditions::new refuses a lock time already past,
    // which the refund checks need.
    let conditions = cdk::nuts::Conditions {
        locktime: Some(locktime),
        pubkeys: Some(vec![buyer]),
        refund_keys: Some(vec![seller]),
        num_sigs: None,
        sig_flag: cdk::nuts::SigFlag::SigInputs,
        num_sigs_refund: None,
    };
    PreMintSecrets::with_conditions(
        keyset,
        Amount::from(tih),
        &SplitTarget::default(),
        &cdk::nuts::SpendingConditions::new_htlc(preimage.into(), Some(conditions)).unwrap(),
        &(0, denoms()).into(),
    )
    .unwrap()
}

/// `proofs` with `key`'s signature, and `preimage` when given.
fn witnessed(
    proofs: &cdk::nuts::Proofs,
    key: &cdk::nuts::SecretKey,
    preimage: Option<&str>,
) -> cdk::nuts::Proofs {
    proofs
        .iter()
        .cloned()
        .map(|mut p| {
            if let Some(pre) = preimage {
                p.add_preimage(pre.into());
            }
            p.sign_p2pk(key.clone()).unwrap();
            p
        })
        .collect()
}

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Locked trades between two wallets (NUT-14 with a refund key) hold
/// across an epoch switch and inside a future epoch: the buyer claims with
/// the invoice's preimage and their key, the seller takes the hashes back
/// after the lock time, and only one of the two is ever signed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_trades_hold_across_epochs() {
    let h = harness().await;
    h.sync().await;
    let k10 = h.active();
    let buyer = cdk::nuts::SecretKey::generate();
    let seller = cdk::nuts::SecretKey::generate();
    let preimage = hex::encode(rand::random::<[u8; 32]>());
    let soon = now_s() + 3600;
    let past = now_s() - 60;

    // Epoch 10: the seller locks three lots, one still locked and two whose
    // lock time has passed.
    let wallet = h.wallet().await;
    let mut lots = Vec::new();
    for locktime in [soon, past, past] {
        let bought = buy(&wallet, 1024).await;
        let out = trade_lock(
            k10,
            1024,
            &preimage,
            buyer.public_key(),
            seller.public_key(),
            locktime,
        );
        lots.push(swap_for(&h, &bought, &out).await.unwrap());
    }
    let [trade, lapsed, raced]: [cdk::nuts::Proofs; 3] = lots.try_into().unwrap();

    // Before the lock time: the preimage without the buyer's key, the
    // buyer's key without the preimage, a wrong preimage and the seller's
    // refund are all refused.
    let mut bare_preimage = trade.clone();
    for p in bare_preimage.iter_mut() {
        p.add_preimage(preimage.clone());
    }
    let wrong = hex::encode(rand::random::<[u8; 32]>());
    for (what, inputs) in [
        ("preimage only", bare_preimage),
        ("key only", witnessed(&trade, &buyer, None)),
        ("wrong preimage", witnessed(&trade, &buyer, Some(&wrong))),
        ("early refund", witnessed(&trade, &seller, None)),
    ] {
        assert!(
            swap_for(&h, &inputs, &plain(k10, 1024)).await.is_err(),
            "{what} was signed"
        );
    }

    // The epoch ends while the lots are locked.
    h.epochs.set_clock(tip_in(11));
    h.sync().await;
    let k11 = h.active();
    assert_ne!(k11, k10);

    // The buyer claims into the new epoch.
    let claimed = swap_for(
        &h,
        &witnessed(&trade, &buyer, Some(&preimage)),
        &plain(k11, 1024),
    )
    .await
    .unwrap();
    assert!(claimed.iter().all(|p| p.keyset_id == k11));
    h.mint.verify_proofs(claimed).await.unwrap();

    // The seller takes a lapsed lot back into the new epoch; someone
    // else's key can't.
    let stranger = cdk::nuts::SecretKey::generate();
    assert!(
        swap_for(&h, &witnessed(&lapsed, &stranger, None), &plain(k11, 1024))
            .await
            .is_err()
    );
    let refunded = swap_for(&h, &witnessed(&lapsed, &seller, None), &plain(k11, 1024))
        .await
        .unwrap();
    h.mint.verify_proofs(refunded).await.unwrap();

    // After the lock time both sides can spend: a claim and a refund sent
    // at once, exactly one is signed.
    let (claim_out, refund_out) = (plain(k11, 1024), plain(k11, 1024));
    let claim_in = witnessed(&raced, &buyer, Some(&preimage));
    let refund_in = witnessed(&raced, &seller, None);
    let (a, b) = futures::join!(
        swap_for(&h, &claim_in, &claim_out),
        swap_for(&h, &refund_in, &refund_out)
    );
    assert!(a.is_ok() != b.is_ok(), "claim {a:?}, refund {b:?}");
    let lost = a.err().or(b.err()).unwrap();
    assert!(
        [11001, 11002].contains(&lost["code"].as_u64().unwrap()),
        "{lost}"
    );

    // A future epoch: vouchers dated to epoch 13 trade inside it before it
    // starts, under the same rules.
    let w2 = h.wallet().await;
    buy(&w2, 2048).await;
    let (_, forward) = h.convert(&w2, 13.into(), 2048).await;
    let k13 = forward[0].keyset_id;
    let locked_out = trade_lock(
        k13,
        2048,
        &preimage,
        buyer.public_key(),
        seller.public_key(),
        soon,
    );
    let locked = swap_for(&h, &forward, &locked_out).await.unwrap();
    assert!(locked.iter().all(|p| p.keyset_id == k13));
    for (what, inputs) in [
        ("key only", witnessed(&locked, &buyer, None)),
        ("early refund", witnessed(&locked, &seller, None)),
    ] {
        assert!(
            swap_for(&h, &inputs, &plain(k13, 2048)).await.is_err(),
            "{what} was signed in epoch 13"
        );
    }
    let claim = witnessed(&locked, &buyer, Some(&preimage));
    // The claim can't leave epoch 13 early...
    let e = swap_for(&h, &claim, &plain(k11, 2048)).await.unwrap_err();
    assert_eq!(e["code"], hashu_cli::epochs::FUTURE_EPOCH_CODE, "{e}");
    // ...and stays in it.
    let held = swap_for(&h, &claim, &plain(k13, 2048)).await.unwrap();
    assert!(held.iter().all(|p| p.keyset_id == k13));

    // A lapsed lock inside epoch 13 goes back to the seller, in epoch 13.
    let w3 = h.wallet().await;
    buy(&w3, 1024).await;
    let (_, forward) = h.convert(&w3, 13.into(), 1024).await;
    let out = trade_lock(
        k13,
        1024,
        &preimage,
        buyer.public_key(),
        seller.public_key(),
        past,
    );
    let lapsed = swap_for(&h, &forward, &out).await.unwrap();
    let back = swap_for(&h, &witnessed(&lapsed, &seller, None), &plain(k13, 1024))
        .await
        .unwrap();
    assert!(back.iter().all(|p| p.keyset_id == k13));
}
