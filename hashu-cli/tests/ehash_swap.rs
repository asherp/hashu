//! Ehash from a trusted pool swapped for TiH, end to end (#227).
//!
//! A real cdk mine over HTTP (fake Lightning rail) with the checkout
//! routes, and a Hashpool stand-in that really signs, checks state, swaps
//! and restores. The payer holds ehash the pool signed; it posts it to
//! `/checkout/api/ehash/swap` and gets a TiH token a stock cdk wallet can
//! receive. The mine keeps the ehash.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bitcoin::bip32::DerivationPath;
use cdk::amount::SplitTarget;
use cdk::mint::{MintBuilder, MintMeltLimits, UnitConfig};
use cdk::nuts::nut02::KeySetVersion;
use cdk::nuts::{
    BlindSignature, BlindedMessage, CurrencyUnit, KeySet, MintKeySet, PreMintSecrets, Proofs,
};
use cdk::wallet::{ReceiveOptions, Wallet};
use cdk::Amount;
use cdk_fake_wallet::FakeWallet;
use hashu_cli::checkout::CheckoutState;
use hashu_cli::ehash_swap::EhashInbox;
use hashu_cli::operator::MintControls;
use hashu_cli::orders::OrderBook;
use hashu_core::hashprice::{HashpriceOracle, HashpriceSample, SampleBuffer};
use hashu_core::redemption::RedemptionLedger;
use hashu_mint::capacity::CapacityBook;
use hashu_mint::lightning::{add_lightning_issuance, lightning_issuer};
use hashu_mint::payment::tih_unit;
use hashu_mint::pricing::MsatPerPihFromHashprice;
use hashu_proxy::meter::HashrateMeter;
use hashu_proxy::ProxyMetrics;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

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

/// Day 7, weighted at share scale 13: one ehash = 32 TiH.
const DAY7: &str = "hash_02abc_1883908330235373";
/// Day 1, flat: no share scale.
const DAY1: &str = "hash_02abc_1883000000000001";
/// Listed as a keyset but not among the epochs.
const UNLISTED: &str = "hash_02abc_1883999999999999";

/// A pool mint that really signs, one keyset per unit, with knobs to lose
/// answers.
struct Pool {
    keysets: Vec<MintKeySet>,
    spent: Mutex<HashSet<String>>,
    signed: Mutex<Vec<(BlindedMessage, BlindSignature)>>,
    /// Swaps whose answer is "lost" (an error after signing).
    lose_swaps: Mutex<u32>,
    /// Restores that answer with nothing.
    lose_restores: Mutex<u32>,
    /// Swaps refused with an error before anything is spent.
    refuse_swaps: Mutex<u32>,
    /// State checks: how many pass first, then how many fail.
    down_checks: Mutex<(u32, u32)>,
}

impl Pool {
    fn new() -> Arc<Self> {
        let amounts: Vec<u64> = (0..16).map(|i| 1u64 << i).collect();
        let keysets = [DAY7, DAY1, UNLISTED]
            .iter()
            .enumerate()
            .map(|(i, u)| {
                MintKeySet::generate_from_seed(
                    &bitcoin::secp256k1::Secp256k1::new(),
                    &[9u8 + i as u8; 32],
                    &amounts,
                    CurrencyUnit::Custom((*u).into()),
                    DerivationPath::master(),
                    0,
                    None,
                    KeySetVersion::Version00,
                )
            })
            .collect();
        Arc::new(Self {
            keysets,
            spent: Mutex::new(HashSet::new()),
            signed: Mutex::new(Vec::new()),
            lose_swaps: Mutex::new(0),
            lose_restores: Mutex::new(0),
            refuse_swaps: Mutex::new(0),
            down_checks: Mutex::new((0, 0)),
        })
    }

    fn keyset(&self, unit: &str) -> &MintKeySet {
        self.keysets
            .iter()
            .find(|k| k.unit == CurrencyUnit::Custom(unit.into()))
            .unwrap()
    }

    fn sign(&self, outputs: &[BlindedMessage]) -> Vec<BlindSignature> {
        outputs
            .iter()
            .map(|o| {
                let ks = self.keysets.iter().find(|k| k.id == o.keyset_id).unwrap();
                let pair = &ks.keys[&o.amount];
                let c = cdk::dhke::sign_message(&pair.secret_key, &o.blinded_secret).unwrap();
                BlindSignature::new(o.amount, c, ks.id, &o.blinded_secret, &pair.secret_key)
                    .unwrap()
            })
            .collect()
    }

    /// `amount` ehash of `unit`, as the pool pays a miner.
    fn pay(&self, unit: &str, amount: u64) -> Proofs {
        let ks = self.keyset(unit);
        let amounts: Vec<u64> = ks.keys.keys().map(|a| u64::from(*a)).collect();
        let pre = PreMintSecrets::random(
            ks.id,
            Amount::from(amount),
            &SplitTarget::None,
            &(0u64, amounts).into(),
        )
        .unwrap();
        let sigs = self.sign(&pre.blinded_messages());
        let keys: cdk::nuts::Keys = ks.keys.clone().into();
        cdk::dhke::construct_proofs(sigs, pre.rs(), pre.secrets(), &keys).unwrap()
    }

    fn is_spent(&self, proofs: &Proofs) -> bool {
        let spent = self.spent.lock().unwrap();
        proofs
            .iter()
            .all(|p| spent.contains(&p.y().unwrap().to_hex()))
    }
}

struct CheckState(Arc<Pool>);
impl Respond for CheckState {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let mut down = self.0.down_checks.lock().unwrap();
        if down.0 > 0 {
            down.0 -= 1;
        } else if down.1 > 0 {
            down.1 -= 1;
            return ResponseTemplate::new(503);
        }
        let b: Value = serde_json::from_slice(&req.body).unwrap();
        let spent = self.0.spent.lock().unwrap();
        let states: Vec<Value> = b["Ys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|y| {
                let s = if spent.contains(y.as_str().unwrap()) {
                    "SPENT"
                } else {
                    "UNSPENT"
                };
                json!({"Y": y, "state": s})
            })
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({ "states": states }))
    }
}

struct Swap(Arc<Pool>);
impl Respond for Swap {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let r: cdk::nuts::SwapRequest = serde_json::from_slice(&req.body).unwrap();
        let mut refuse = self.0.refuse_swaps.lock().unwrap();
        if *refuse > 0 {
            *refuse -= 1;
            return ResponseTemplate::new(502);
        }
        let mut spent = self.0.spent.lock().unwrap();
        for p in r.inputs() {
            let Some(ks) = self.0.keysets.iter().find(|k| k.id == p.keyset_id) else {
                return ResponseTemplate::new(400)
                    .set_body_json(json!({"detail": "unknown keyset"}));
            };
            let pair = &ks.keys[&p.amount];
            if cdk::dhke::verify_message(&pair.secret_key, p.c, p.secret.as_bytes()).is_err() {
                return ResponseTemplate::new(400).set_body_json(json!({"detail": "bad proof"}));
            }
            if spent.contains(&p.y().unwrap().to_hex()) {
                return ResponseTemplate::new(400).set_body_json(json!({"detail": "spent"}));
            }
        }
        for p in r.inputs() {
            spent.insert(p.y().unwrap().to_hex());
        }
        let sigs = self.0.sign(r.outputs());
        for (o, s) in r.outputs().iter().zip(&sigs) {
            self.0.signed.lock().unwrap().push((o.clone(), s.clone()));
        }
        let mut lose = self.0.lose_swaps.lock().unwrap();
        if *lose > 0 {
            *lose -= 1;
            return ResponseTemplate::new(502);
        }
        ResponseTemplate::new(200).set_body_json(json!({ "signatures": sigs }))
    }
}

struct Restore(Arc<Pool>);
impl Respond for Restore {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let mut lose = self.0.lose_restores.lock().unwrap();
        if *lose > 0 {
            *lose -= 1;
            return ResponseTemplate::new(502);
        }
        let b: Value = serde_json::from_slice(&req.body).unwrap();
        let want: Vec<BlindedMessage> = serde_json::from_value(b["outputs"].clone()).unwrap();
        let signed = self.0.signed.lock().unwrap();
        let (outs, sigs): (Vec<_>, Vec<_>) = signed
            .iter()
            .filter(|(o, _)| want.iter().any(|w| w.blinded_secret == o.blinded_secret))
            .cloned()
            .unzip();
        ResponseTemplate::new(200).set_body_json(json!({"outputs": outs, "signatures": sigs}))
    }
}

async fn pool_server(pool: Arc<Pool>) -> MockServer {
    let s = MockServer::start().await;
    let listed: Vec<Value> = pool
        .keysets
        .iter()
        .map(|k| json!({"id": k.id.to_string(), "unit": k.unit.to_string(), "active": true}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/v1/keysets"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "keysets": listed })))
        .mount(&s)
        .await;
    for k in &pool.keysets {
        let public = KeySet {
            id: k.id,
            unit: k.unit.clone(),
            active: Some(true),
            keys: k.keys.clone().into(),
            input_fee_ppk: 0,
            final_expiry: None,
        };
        Mock::given(method("GET"))
            .and(path(format!("/v1/keys/{}", k.id)))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"keysets": [public]})))
            .mount(&s)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/v1/ehash/epochs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "next_share_scale": 13,
            "epochs": [
                {"unit": DAY1, "number": 1, "share_scale": null},
                {"unit": DAY7, "number": 7, "share_scale": 13},
            ]
        })))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/checkstate"))
        .respond_with(CheckState(pool.clone()))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/swap"))
        .respond_with(Swap(pool.clone()))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/restore"))
        .respond_with(Restore(pool.clone()))
        .mount(&s)
        .await;
    s
}

/// No stock limit.
fn uncapped() -> Arc<CapacityBook> {
    let cap = Arc::new(CapacityBook::new());
    cap.set_limit(Some(false));
    cap
}

struct Mine {
    url: String,
    controls: Arc<MintControls>,
    inbox: Arc<EhashInbox>,
    _dir: tempfile::TempDir,
}

/// A mine selling TiH over a fake Lightning rail, with the checkout on the
/// same listener; `inbox` decides whether it keeps an ehash store.
async fn mine(inbox: bool, capacity: Arc<CapacityBook>) -> Mine {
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
    let controls = Arc::new(MintControls::with_capacity(0, capacity));
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(EhashInbox::in_data_dir(dir.path()).unwrap());
    let state = CheckoutState::new(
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
    );
    let state = Arc::new(if inbox {
        state.with_ehash_inbox(store.clone())
    } else {
        state
    });
    let app = cdk_axum::create_mint_router(mint.clone(), vec!["bolt11".to_string()])
        .await
        .unwrap()
        .merge(hashu_cli::checkout::router(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Mine {
        url,
        controls,
        inbox: store,
        _dir: dir,
    }
}

async fn swap(mine: &str, body: Value) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(format!("{mine}/checkout/api/ehash/swap"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let code = r.status().as_u16();
    (code, r.json().await.unwrap_or_default())
}

fn error(v: &Value) -> String {
    v["error"].as_str().unwrap_or_default().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn ehash_from_a_trusted_pool_buys_tih() {
    let pool = Pool::new();
    let server = pool_server(pool.clone()).await;
    let pool_url = server.uri();
    let m = mine(true, uncapped()).await;

    // Not trusted yet: refused, nothing spent.
    let paid = pool.pay(DAY7, 64);
    let body = json!({ "mint": pool_url, "unit": DAY7, "proofs": paid });
    let (code, v) = swap(&m.url, body.clone()).await;
    assert_eq!(code, 400, "{v}");
    assert_eq!(error(&v), "this mine takes no ehash");
    m.controls.add_trusted_ehash_mint(&pool_url).unwrap();
    let (code, v) = swap(
        &m.url,
        json!({ "mint": "https://other.example", "proofs": paid }),
    )
    .await;
    assert_eq!(code, 400);
    assert!(error(&v).contains("only from"), "{v}");

    // Refusals that spend nothing.
    let flat = pool.pay(DAY1, 64);
    let unlisted = pool.pay(UNLISTED, 64);
    let small = pool.pay(DAY7, 31);
    let mut mixed = pool.pay(DAY7, 32);
    mixed.extend(pool.pay(DAY1, 32));
    let mut forged = pool.pay(DAY7, 32);
    forged.extend(pool.pay(DAY7, 32));
    forged[0].c = forged[1].c;
    let mut foreign = pool.pay(DAY7, 64);
    foreign[0].keyset_id = cdk::nuts::Id::from_bytes(&[0, 1, 2, 3, 4, 5, 6, 7]).unwrap();
    for (body, code, needle) in [
        (json!({ "mint": pool_url, "proofs": [] }), 400, "no proofs"),
        (json!({ "mint": pool_url }), 400, "not an ehash payment"),
        (
            json!({ "mint": pool_url, "proofs": flat }),
            400,
            "flat epoch",
        ),
        (
            json!({ "mint": pool_url, "proofs": unlisted }),
            400,
            "doesn't list",
        ),
        (
            json!({ "mint": pool_url, "proofs": small }),
            400,
            "smallest swap is 1024 TiH (32 ehash",
        ),
        (
            json!({ "mint": pool_url, "proofs": mixed }),
            400,
            "more than one day",
        ),
        (
            json!({ "mint": pool_url, "proofs": foreign }),
            400,
            "doesn't know keyset",
        ),
        (
            json!({ "mint": pool_url, "unit": DAY1, "proofs": paid }),
            400,
            "not hash_",
        ),
        (
            json!({ "mint": pool_url, "proofs": paid, "expect_tih": 64 }),
            409,
            "is 2048 TiH",
        ),
        (
            json!({ "mint": pool_url, "proofs": forged }),
            400,
            "refused the ehash",
        ),
    ] {
        let (c, v) = swap(&m.url, body).await;
        assert_eq!(c, code, "{needle}: {v}");
        assert!(error(&v).contains(needle), "{needle}: {v}");
        assert!(
            error(&v).contains("Nothing was spent")
                || needle == "no proofs"
                || needle == "not an ehash payment",
            "{v}"
        );
    }
    assert!(!pool.is_spent(&paid));
    assert!(m.inbox.pending().is_empty());

    // Paused sales: refused too.
    m.controls.set_issuance_paused(true);
    let (code, v) = swap(&m.url, body.clone()).await;
    assert_eq!(code, 503, "{v}");
    m.controls.set_issuance_paused(false);

    // The pool can't check the ehash: refused, nothing spent.
    *pool.down_checks.lock().unwrap() = (0, 1);
    let (code, v) = swap(&m.url, body.clone()).await;
    assert_eq!(code, 502, "{v}");
    assert!(error(&v).contains("couldn't check"), "{v}");

    // The swap, with the pool's first answer lost (restored, NUT-09).
    *pool.lose_swaps.lock().unwrap() = 1;
    let (code, v) = swap(
        &m.url,
        json!({ "mint": format!("{pool_url}/"), "unit": DAY7, "proofs": paid, "expect_tih": 2048 }),
    )
    .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["amount_tih"], 2048);
    assert_eq!(v["ehash"], 64);
    assert_eq!(v["share_scale"], 13);
    assert_eq!(v["tih_per_ehash"], 32);
    assert_eq!(v["epoch"], 7);
    assert_eq!(v["unit"], DAY7);
    assert!(pool.is_spent(&paid));

    // A stock wallet receives the TiH.
    let wallet = Wallet::new(
        &m.url,
        CurrencyUnit::Custom("tih".into()),
        Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap()),
        std::array::from_fn(|_| rand::random()),
        None,
    )
    .unwrap();
    let got = wallet
        .receive(v["token"].as_str().unwrap(), ReceiveOptions::default())
        .await
        .unwrap();
    assert_eq!(u64::from(got), 2048);

    // The mine holds the ehash, as proofs of its own.
    assert_eq!(m.inbox.held(&pool_url).get(DAY7), Some(&64));
    let held = m.inbox.proofs(&pool_url, DAY7);
    assert!(!pool.is_spent(&held));
    let swaps = m.inbox.swaps();
    assert_eq!(swaps.len(), 1);
    assert!(swaps[0].issued);
    assert_eq!(m.inbox.summary(&pool_url)["tih_issued"], 2048);

    // The same ehash again: already spent.
    let (code, v) = swap(&m.url, body).await;
    assert_eq!(code, 400);
    assert!(error(&v).contains("already spent"), "{v}");

    // Swap and restore both lost: the swap waits, the payer is told, and
    // the retry lands it once the pool answers again.
    let lost = pool.pay(DAY7, 32);
    *pool.lose_swaps.lock().unwrap() = 1;
    *pool.lose_restores.lock().unwrap() = 1;
    let (code, v) = swap(&m.url, json!({ "mint": pool_url, "proofs": lost })).await;
    assert_eq!(code, 502, "{v}");
    assert!(error(&v).contains("answer was lost"), "{v}");
    assert_eq!(m.inbox.pending().len(), 1);
    assert_eq!(m.inbox.summary(&pool_url)["pending"], 1);
    assert_eq!(m.inbox.retry_pending().await, 1);
    assert!(m.inbox.pending().is_empty());
    assert_eq!(m.inbox.held(&pool_url).get(DAY7), Some(&96));
    // Its TiH weren't minted: the operator sees it as unissued.
    assert_eq!(m.inbox.summary(&pool_url)["unissued"][0]["tih"], 1024);

    // The pool fails the swap and can't say whether it took the ehash: the
    // swap waits; when the pool shows it never took it, it is dropped.
    let unsure = pool.pay(DAY7, 32);
    *pool.refuse_swaps.lock().unwrap() = 2;
    *pool.down_checks.lock().unwrap() = (1, 1);
    let (code, v) = swap(&m.url, json!({ "mint": pool_url, "proofs": unsure })).await;
    assert_eq!(code, 502, "{v}");
    assert!(error(&v).contains("answer was lost"), "{v}");
    assert_eq!(m.inbox.pending().len(), 1);
    assert_eq!(m.inbox.retry_pending().await, 0);
    assert!(m.inbox.pending().is_empty());
    assert!(!pool.is_spent(&unsure));
}

#[tokio::test(flavor = "multi_thread")]
async fn ehash_swaps_respect_the_stock_and_the_store() {
    let pool = Pool::new();
    let server = pool_server(pool.clone()).await;
    let pool_url = server.uri();

    // No ehash store: refused.
    let m = mine(false, uncapped()).await;
    m.controls.add_trusted_ehash_mint(&pool_url).unwrap();
    let paid = pool.pay(DAY7, 64);
    let (code, v) = swap(&m.url, json!({ "mint": pool_url, "proofs": paid })).await;
    assert_eq!(code, 400);
    assert_eq!(error(&v), "this mine takes no ehash");

    // Sold out: refused before anything is taken.
    let cap = Arc::new(CapacityBook::new());
    cap.set_limit(Some(true));
    let m = mine(true, cap).await;
    m.controls.add_trusted_ehash_mint(&pool_url).unwrap();
    let (code, v) = swap(&m.url, json!({ "mint": pool_url, "proofs": paid })).await;
    assert_eq!(code, 409, "{v}");
    assert!(!pool.is_spent(&paid));

    // A pool that doesn't answer.
    m.controls
        .add_trusted_ehash_mint("http://127.0.0.1:9")
        .unwrap();
    let (code, v) = swap(
        &m.url,
        json!({ "mint": "http://127.0.0.1:9", "proofs": paid }),
    )
    .await;
    assert_eq!(code, 502, "{v}");
    assert!(error(&v).contains("keysets"), "{v}");
}
