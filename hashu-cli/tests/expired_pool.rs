//! Expired epochs mined into a designated pool, end to end (#228).
//!
//! A real cdk mint with epochs on (clock set by hand), a stock cdk wallet
//! and a Hashpool mint stand-in that really signs. Vouchers sold in epoch
//! 10 are left unspent; when epoch 11 starts the mine seals epoch 10's
//! keyset, opens its own redemption for the unspent TiH into the pool,
//! collects the ehash the pool pays for that work and settles the pot.
//!
//! Its own test binary: the designated pool is process-wide.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bitcoin::bip32::DerivationPath;
use cdk::amount::SplitTarget;
use cdk::mint::{MintBuilder, MintMeltLimits, UnitConfig};
use cdk::nuts::nut00::KnownMethod;
use cdk::nuts::nut02::KeySetVersion;
use cdk::nuts::{
    BlindSignature, BlindedMessage, CurrencyUnit, KeySet, MintKeySet, MintRequest, PaymentMethod,
    PublicKey,
};
use cdk::wallet::Wallet;
use cdk::Amount;
use cdk_fake_wallet::FakeWallet;
use hashu_cli::expired::STALL_WORK;
use hashu_core::epoch::{EpochClock, Supply};
use hashu_core::hashprice::{HashpriceOracle, HashpriceSample, SampleBuffer};
use hashu_core::redemption::{RedemptionLedger, RedemptionState};
use hashu_mint::epoch::{build_mint, EpochConverter, Epochs, PlanInput, METHOD as EPOCH};
use hashu_mint::hashpool;
use hashu_mint::lightning::{add_lightning_issuance, lightning_issuer};
use hashu_mint::melt::{HashrateMelter, METHOD as HASHRATE};
use hashu_mint::payment::tih_unit;
use hashu_mint::pricing::MsatPerPihFromHashprice;
use hashu_proxy::router::Router;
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

async fn harness(pool: Arc<hashu_cli::expired::ExpiredPool>) -> Harness {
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
    b.add_payment_processor(
        tih_unit(),
        PaymentMethod::Custom(hashu_mint::expired_pot::METHOD.into()),
        MintMeltLimits::new(1, 1 << 20),
        hashu_mint::detail::public(hashu_mint::expired_pot::ExpiredClaimer::new(
            pool.pots.clone(),
        )),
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

    let app = cdk_axum::create_mint_router(
        mint.clone(),
        vec![
            HASHRATE.into(),
            EPOCH.into(),
            hashu_mint::expired_pot::METHOD.into(),
        ],
    )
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
        let _ = wallet.check_mint_quote_status(&quote.id).await;
        if let Ok(p) = wallet.mint(&quote.id, SplitTarget::default(), None).await {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("mint quote never paid")
}

/// Tests that make their pool the mine's operator pool (a global) run one
/// at a time.
static OPERATOR_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const UNIT: &str = "hash_02abc_1883908330235373";
const POOL_PUB: &str = "02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A Hashpool mint that really signs, with one epoch unit. Quotes are
/// added by the test as shares "land".
struct Pool {
    keyset: MintKeySet,
    owner: Mutex<Option<PublicKey>>,
    quotes: Mutex<Vec<Value>>,
    signed: Mutex<Vec<(BlindedMessage, BlindSignature)>>,
    /// The unit's share scale as `/v1/ehash/epochs` lists it (13: one
    /// ehash is 32 TiH; null: a flat epoch).
    scale: Mutex<Value>,
    /// The day is paid out (its pot is known).
    paid: Mutex<bool>,
}

impl Pool {
    fn new() -> Arc<Self> {
        let amounts: Vec<u64> = (0..16).map(|i| 1u64 << i).collect();
        Arc::new(Self {
            keyset: MintKeySet::generate_from_seed(
                &bitcoin::secp256k1::Secp256k1::new(),
                &[9u8; 32],
                &amounts,
                CurrencyUnit::Custom(UNIT.into()),
                DerivationPath::master(),
                0,
                None,
                KeySetVersion::Version00,
            ),
            owner: Mutex::new(None),
            quotes: Mutex::new(Vec::new()),
            signed: Mutex::new(Vec::new()),
            scale: Mutex::new(json!(13)),
            paid: Mutex::new(false),
        })
    }

    fn sign(&self, outputs: &[BlindedMessage]) -> Vec<BlindSignature> {
        outputs
            .iter()
            .map(|o| {
                let pair = &self.keyset.keys[&o.amount];
                let c = cdk::dhke::sign_message(&pair.secret_key, &o.blinded_secret).unwrap();
                BlindSignature::new(
                    o.amount,
                    c,
                    self.keyset.id,
                    &o.blinded_secret,
                    &pair.secret_key,
                )
                .unwrap()
            })
            .collect()
    }

    /// A share quote of `amount` ehash for the mine's key.
    fn pays(&self, id: &str, amount: u64) {
        self.quotes.lock().unwrap().push(
            json!({"quote": id, "unit": UNIT, "method": "ehash", "state": "PAID", "amount": amount}),
        );
    }
}

struct EhashEpochs(Arc<Pool>);
impl Respond for EhashEpochs {
    fn respond(&self, _req: &Request) -> ResponseTemplate {
        let scale = self.0.scale.lock().unwrap().clone();
        let mut day = json!({"unit": UNIT, "share_scale": scale});
        if *self.0.paid.lock().unwrap() {
            day["pot_sats"] = json!(1000);
            day["paid_msat"] = json!(1_000_000);
            day["settled_at"] = json!(1);
        }
        ResponseTemplate::new(200).set_body_json(json!({ "epochs": [day] }))
    }
}

struct Lookup(Arc<Pool>);
impl Respond for Lookup {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let b: Value = serde_json::from_slice(&req.body).unwrap();
        let pk = PublicKey::from_hex(b["pubkeys"][0].as_str().unwrap()).unwrap();
        *self.0.owner.lock().unwrap() = Some(pk);
        // Paid quotes are listed until minted.
        let quotes = self.0.quotes.lock().unwrap().clone();
        ResponseTemplate::new(200).set_body_json(json!({"quotes": quotes}))
    }
}

struct MintEhash(Arc<Pool>);
impl Respond for MintEhash {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let r: MintRequest<String> = serde_json::from_slice(&req.body).unwrap();
        let owner = self.0.owner.lock().unwrap().unwrap();
        if r.verify_signature(owner).is_err() {
            return ResponseTemplate::new(400).set_body_json(json!({"detail": "bad signature"}));
        }
        self.0
            .quotes
            .lock()
            .unwrap()
            .retain(|q| q["quote"] != r.quote.as_str());
        ResponseTemplate::new(200).set_body_json(json!({"signatures": self.0.sign(&r.outputs)}))
    }
}

/// Swaps; the first answer is "lost" (an error after signing), so the mine
/// has to restore the signatures.
struct Swap(Arc<Pool>, Mutex<bool>);
impl Respond for Swap {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let r: cdk::nuts::SwapRequest = serde_json::from_slice(&req.body).unwrap();
        for p in r.inputs() {
            let pair = &self.0.keyset.keys[&p.amount];
            if cdk::dhke::verify_message(&pair.secret_key, p.c, p.secret.as_bytes()).is_err() {
                return ResponseTemplate::new(400).set_body_json(json!({"detail": "bad proof"}));
            }
        }
        let sigs = self.0.sign(r.outputs());
        for (o, s) in r.outputs().iter().zip(&sigs) {
            self.0.signed.lock().unwrap().push((o.clone(), s.clone()));
        }
        let mut first = self.1.lock().unwrap();
        if *first {
            *first = false;
            return ResponseTemplate::new(502);
        }
        ResponseTemplate::new(200).set_body_json(json!({"signatures": sigs}))
    }
}

struct Restore(Arc<Pool>);
impl Respond for Restore {
    fn respond(&self, req: &Request) -> ResponseTemplate {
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
    let public = KeySet {
        id: pool.keyset.id,
        unit: pool.keyset.unit.clone(),
        active: Some(true),
        keys: pool.keyset.keys.clone().into(),
        input_fee_ppk: 0,
        final_expiry: None,
    };
    Mock::given(method("GET"))
        .and(path("/v1/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"pubkey": POOL_PUB})))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/keysets"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"keysets": [{"id": pool.keyset.id.to_string(), "unit": UNIT, "active": true}]}),
        ))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/v1/keys/{}", pool.keyset.id)))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"keysets": [public]})))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/ehash/epochs"))
        .respond_with(EhashEpochs(pool.clone()))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/mint/quote/pubkey"))
        .respond_with(Lookup(pool.clone()))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/mint/ehash"))
        .respond_with(MintEhash(pool.clone()))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/swap"))
        .respond_with(Swap(pool.clone(), Mutex::new(true)))
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/restore"))
        .respond_with(Restore(pool.clone()))
        .mount(&s)
        .await;
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_vouchers_are_mined_into_the_designated_pool() {
    let pool = Pool::new();
    let server = pool_server(pool.clone()).await;
    let cfg = hashu_cli::expired::config(
        Some(&server.uri()),
        Some("stratum+tcp://pool.example:3333"),
        "hashu",
        true,
    )
    .unwrap()
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut p = hashu_cli::expired::ExpiredPool::open(cfg, &SEED, dir.path()).unwrap();
    p.settle_after = Duration::ZERO;
    let p = Arc::new(p);
    let _one = OPERATOR_LOCK.lock().await;
    hashu_cli::expired::set_operator(p.clone());
    let h = harness(p.clone()).await;
    h.sync().await;
    let k10 = h.active();
    let router = Router::new("default:3333", h.ledger.clone());

    // Epoch 10: two holders buy; nothing is sealed while it runs.
    let a = h.wallet().await;
    let b = h.wallet().await;
    buy(&a, 2048).await;
    let held = buy(&b, 1024).await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert!(p.pots.all().is_empty());
    assert_eq!(p.refusal([k10.to_string().as_str()]), None);
    let before = hashu_cli::operator::obligations_for(&h.mint, &h.ledger, None, Some(&h.epochs))
        .await
        .unwrap();
    assert_eq!(before.in_circulation, 3072);

    // Epoch 11: epoch 10 is sealed and its 3,072 unspent TiH are mined
    // into the pool by the mine's own redemption.
    h.epochs.set_clock(tip_in(11));
    h.sync().await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10.to_string()).expect("sealed");
    assert_eq!((pot.epoch, pot.owed_tih, pot.opened_tih), (10, 3072, 3072));
    assert_eq!(pot.tranches.len(), 1);
    let rid = pot.tranches[0].parse().unwrap();
    let r = h.ledger.get(&rid).unwrap();
    assert_eq!(r.pool_url, "stratum+tcp://pool.example:3333");
    assert_eq!(r.worker_name, p.user);
    assert!(p.user.starts_with("02") && p.user.ends_with(".hashu"));
    // No rate proven yet: no cap.
    assert_eq!(router.rate_cap(&rid), None);
    // The TiH are owed as pool work now, not as vouchers.
    let after = hashu_cli::operator::obligations_for(&h.mint, &h.ledger, None, Some(&h.epochs))
        .await
        .unwrap();
    assert_eq!(after.in_circulation, 0);
    assert!(
        (after.total_owed() - 3072.0).abs() < 1.0,
        "{}",
        after.total_owed()
    );

    // The index says where expired epochs go.
    let index = h.get("/v1/hashu/epochs").await;
    let sealed = &index["expired_pool"]["sealed"][k10.to_string()];
    assert_eq!(sealed["owed_tih"], 3072);
    assert_eq!(sealed["settled"], false);

    // Sealed: the vouchers no longer swap, convert or redeem.
    let r = h
        .http
        .post(format!("{}/v1/swap", h.url))
        .json(&json!({"inputs": held, "outputs": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["code"], hashu_cli::expired::EXPIRED_EPOCH_CODE);
    assert!(body["detail"]
        .as_str()
        .unwrap()
        .contains("epoch 10 has ended"));
    assert!(b
        .swap(
            None,
            SplitTarget::default(),
            held.clone(),
            None,
            false,
            false
        )
        .await
        .is_err());

    // A proven rate caps the mine's redemption at three times it.
    p.pots.raise_proven(1e12);
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert_eq!(router.rate_cap(&rid), Some(3e12));

    // The work is delivered and the pool pays 96 ehash for it: collected
    // into epoch 10's pot, which settles.
    h.ledger.credit_share(&rid, 3072.0 * 256.0).unwrap();
    assert_eq!(
        h.ledger.get(&rid).unwrap().state,
        RedemptionState::Completed
    );
    pool.pays("q1", 64);
    pool.pays("q2", 32);
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10.to_string()).unwrap();
    assert_eq!(pot.held()[UNIT], 96);
    assert!(pot.mined_ms.is_some());
    assert!(pot.settled);
    // Holder b's third of the owed TiH is a third of the ehash.
    assert_eq!(pot.share_of(1024)[UNIT], 32);
    assert_eq!(hashpool::total(&pot.units[UNIT]), 96);
    // Nothing more owed once mined.
    let done = hashu_cli::operator::obligations_for(&h.mint, &h.ledger, None, Some(&h.epochs))
        .await
        .unwrap();
    assert!(done.total_owed() < 1.0, "{}", done.total_owed());

    // Holder b claims with all 1,024 of its epoch-10 TiH: no change, one
    // epoch, the quote's amount.
    let claim = |nonce: &str, amount: u64| {
        json!({"epoch": 10, "amount_tih": amount, "nonce": nonce}).to_string()
    };
    let over = b
        .melt_quote(
            PaymentMethod::Custom("expired".into()),
            claim("x", 4096),
            None,
            None,
        )
        .await;
    assert!(over.is_err(), "past what is unclaimed");
    let q = b
        .melt_quote(
            PaymentMethod::Custom("expired".into()),
            claim("b", 1024),
            None,
            None,
        )
        .await
        .unwrap();
    let quote = q.id.to_string();
    // Not paid yet: nothing to fetch.
    let early = h
        .http
        .post(format!("{}/v1/hashu/epochs/claim/{quote}", h.url))
        .send()
        .await
        .unwrap();
    assert_eq!(early.status(), 409);
    // Inputs short of the claim: refused, nothing spent.
    let half: Vec<cdk::nuts::Proof> = Vec::new();
    let bad = h
        .http
        .post(format!("{}/v1/melt/expired", h.url))
        .json(&json!({"quote": quote, "inputs": half}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);
    let r = h
        .http
        .post(format!("{}/v1/melt/expired", h.url))
        .json(&json!({"quote": quote, "inputs": held}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let paid: Value = h
        .http
        .post(format!("{}/v1/hashu/epochs/claim/{quote}", h.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(paid["done"], true, "{paid}");
    assert_eq!(paid["share"][UNIT], 32);
    let token: cdk::nuts::Token = paid["tokens"][UNIT].as_str().unwrap().parse().unwrap();
    assert_eq!(u64::from(token.value().unwrap()), 32);
    // Fetching again hands back the same token; the rest stays in the pot.
    let again: Value = h.get(&format!("/v1/hashu/epochs/claim/{quote}")).await;
    assert_eq!(again["tokens"], paid["tokens"]);
    let pot = p.pots.get(&k10.to_string()).unwrap();
    assert_eq!(pot.held()[UNIT], 64);
    assert_eq!(pot.claimed_tih, 1024);
    // The owed count holds: spent claim inputs plus claimed.
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10.to_string()).unwrap();
    assert_eq!((pot.owed_tih, pot.tranches.len()), (3072, 1));
    // The vouchers are spent.
    let replay = b
        .melt_quote(
            PaymentMethod::Custom("expired".into()),
            claim("b2", 1024),
            None,
            None,
        )
        .await;
    let r = h
        .http
        .post(format!("{}/v1/melt/expired", h.url))
        .json(
            &json!({"quote": replay.map(|q| q.id.to_string()).unwrap_or_default(), "inputs": held}),
        )
        .send()
        .await
        .unwrap();
    assert!(!r.status().is_success());
    drop(a);
}

/// Turned off by the operator, an ended epoch isn't sealed (it keeps 1:1);
/// what was sealed before is still counted. Back on, sealing restarts at
/// the epoch running then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turned_off_seals_nothing_new_and_back_on_starts_at_the_current_epoch() {
    let cfg = hashu_cli::expired::config(
        Some("http://127.0.0.1:9"),
        Some("stratum+tcp://pool.example:3333"),
        "hashu",
        true,
    )
    .unwrap()
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let p = Arc::new(hashu_cli::expired::ExpiredPool::open(cfg, &SEED, dir.path()).unwrap());
    let h = harness(p.clone()).await;
    h.sync().await;
    let router = Router::new("default:3333", h.ledger.clone());
    let k10 = h.active();
    let a = h.wallet().await;
    buy(&a, 1024).await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert_eq!(p.pots.since(), Some(10));
    assert!(p.sealing());

    // Off: epoch 10 ends unsealed.
    p.set_sealing(false);
    h.epochs.set_clock(tip_in(11));
    h.sync().await;
    let k11 = h.active();
    buy(&a, 1024).await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert!(p.pots.all().is_empty());
    assert_eq!(p.refusal([k10.to_string().as_str()]), None);
    assert_eq!(p.summary()["sealing"], false);

    // Back on in epoch 11: 10 stays 1:1, 11 is sealed when it ends.
    p.pots.restart_since();
    p.set_sealing(true);
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert_eq!(p.pots.since(), Some(11));
    h.epochs.set_clock(tip_in(12));
    h.sync().await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert!(p.pots.get(&k10.to_string()).is_none());
    assert_eq!(p.pots.get(&k11.to_string()).unwrap().owed_tih, 1024);

    // Off again: epoch 12 ends unsealed, but sealed epoch 11 still counts.
    p.set_sealing(false);
    let k12 = h.active();
    h.epochs.set_clock(tip_in(13));
    h.sync().await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert!(p.pots.get(&k12.to_string()).is_none());
    assert!(p.pots.get(&k11.to_string()).is_some());
    assert!(p.refusal([k11.to_string().as_str()]).is_some());
}

/// Backup pools: the mine's own redemption lists them as fallbacks, with
/// its own key at each pool's mint; the rate cap follows the pool serving
/// now; ehash collected from a backup is paid out of that pool's mint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_pools_take_over_and_their_ehash_is_paid_from_their_mint() {
    let main_pool = Pool::new();
    let main_server = pool_server(main_pool.clone()).await;
    let backup = Pool::new();
    let backup_server = pool_server(backup.clone()).await;
    let main = hashu_cli::expired::config(
        Some(&main_server.uri()),
        Some("stratum+tcp://main.example:3333"),
        "hashu",
        true,
    )
    .unwrap()
    .unwrap();
    let cfg = hashu_cli::expired::check_backups(
        &main,
        &[(
            format!("{}/", backup_server.uri()),
            "stratum+tcp://backup.example:3333".into(),
        )],
    )
    .unwrap();
    // Refused: the main pool again, a pool twice, too many, a bad URL.
    let dup = (main_server.uri(), "stratum+tcp://x.example:1".to_string());
    assert!(hashu_cli::expired::check_backups(&main, &[dup]).is_err());
    let b = (backup_server.uri(), "stratum+tcp://x.example:1".to_string());
    assert!(hashu_cli::expired::check_backups(&main, &[b.clone(), b.clone()]).is_err());
    let many: Vec<_> = (0..4)
        .map(|i| {
            (
                format!("https://p{i}.example"),
                "stratum+tcp://x.example:1".to_string(),
            )
        })
        .collect();
    assert!(hashu_cli::expired::check_backups(&main, &many).is_err());
    assert!(hashu_cli::expired::check_backups(
        &main,
        &[("ftp://x".into(), "stratum+tcp://x:1".into())]
    )
    .is_err());

    let dir = tempfile::tempdir().unwrap();
    let mut p = hashu_cli::expired::ExpiredPool::open(cfg, &SEED, dir.path()).unwrap();
    p.settle_after = Duration::ZERO;
    let p = Arc::new(p);
    let h = harness(p.clone()).await;
    h.sync().await;
    let router = Router::new("default:3333", h.ledger.clone());
    let k10 = h.active();
    let a = h.wallet().await;
    buy(&a, 1024).await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert_eq!(p.summary()["backups"][0]["mint"], backup_server.uri());

    // Epoch 11: epoch 10 mines with the backup as its fallback.
    h.epochs.set_clock(tip_in(11));
    h.sync().await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10.to_string()).unwrap();
    let rid = pot.tranches[0].parse().unwrap();
    let r = h.ledger.get(&rid).unwrap();
    assert_eq!(r.pool_url, "stratum+tcp://main.example:3333");
    assert_eq!(r.fallbacks.len(), 1);
    assert_eq!(r.fallbacks[0].pool_url, "stratum+tcp://backup.example:3333");
    let backup_user = p.user_at(&backup_server.uri()).unwrap();
    assert_eq!(r.fallbacks[0].worker_name, backup_user);
    assert_ne!(backup_user, p.user, "a key of its own at each pool");
    assert_eq!(p.pots.mined_mints().len(), 2);

    // The backup serves now: the cap follows its proven rate.
    p.pots.raise_proven_at(&backup_server.uri(), 2e12);
    h.ledger
        .set_serving_pools([(rid, 1usize)].into_iter().collect());
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert_eq!(router.rate_cap(&rid), Some(6e12));
    h.ledger
        .set_serving_pools([(rid, 0usize)].into_iter().collect());
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert_eq!(
        router.rate_cap(&rid),
        None,
        "nothing proven at the main pool"
    );

    // Mined; the backup paid for it.
    h.ledger.credit_share(&rid, 1024.0 * 256.0).unwrap();
    backup.pays("q1", 32);
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10.to_string()).unwrap();
    assert!(pot.settled);
    assert_eq!(pot.held()[UNIT], 32);
    assert_eq!(pot.unit_mints[UNIT], backup_server.uri());
    assert_eq!(
        p.summary()["sealed"][k10.to_string()]["pools"][UNIT],
        backup_server.uri()
    );

    // A claim is paid from the backup's mint (its first answer is lost,
    // so the second fetch finishes it).
    p.pots.claim(&k10.to_string(), "c1", 1024).unwrap();
    let claim = match p.pay_claim("c1").await {
        Ok(c) => c,
        Err(_) => p.pay_claim("c1").await.unwrap(),
    };
    let token: cdk::nuts::Token = claim.tokens[UNIT].parse().unwrap();
    assert_eq!(
        token.mint_url().unwrap().to_string().trim_end_matches('/'),
        backup_server.uri()
    );
    assert_eq!(u64::from(token.value().unwrap()), 32);
    drop(main_pool);
}

/// The pool pays less than the work sent (a new key's entry fee): the pot
/// isn't settled until a top-up tranche into the same key has been paid for
/// too. A pot settled before this check existed is reopened and topped up
/// the same way; one whose pool gives no share scale settles on the work
/// sent; top-ups stop at half of what is owed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pot_settles_only_once_the_pools_pay_covers_what_is_owed() {
    let pool = Pool::new();
    let server = pool_server(pool.clone()).await;
    let cfg = hashu_cli::expired::config(
        Some(&server.uri()),
        Some("stratum+tcp://pool.example:3333"),
        "hashu",
        true,
    )
    .unwrap()
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut p = hashu_cli::expired::ExpiredPool::open(cfg, &SEED, dir.path()).unwrap();
    p.settle_after = Duration::ZERO;
    let p = Arc::new(p);
    let h = harness(p.clone()).await;
    h.sync().await;
    let k10 = h.active().to_string();
    let router = Router::new("default:3333", h.ledger.clone());
    let a = h.wallet().await;
    buy(&a, 4096).await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();

    // Epoch 11: epoch 10's 4,096 TiH are mined, but the pool pays for only
    // 3,072 of them (96 ehash × 32 TiH): the first minutes earned nothing.
    h.epochs.set_clock(tip_in(11));
    h.sync().await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10).unwrap();
    let r1 = pot.tranches[0].parse().unwrap();
    h.ledger.credit_share(&r1, 4096.0 * 256.0).unwrap();
    pool.pays("q1", 96);
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10).unwrap();
    assert!(!pot.settled, "short by 1,024 TiH: not settled");
    assert_eq!(pot.earned[UNIT], 96);
    assert_eq!((pot.tranches.len(), pot.topup_tih), (2, 1024));
    assert_eq!(pot.mined_ms, None, "the top-up is mining");
    let r2 = pot.tranches[1].parse().unwrap();
    let top = h.ledger.get(&r2).unwrap();
    assert_eq!(top.amount_tih, 1024);
    assert_eq!(top.worker_name, p.user, "into the same key");
    // Claims wait for it.
    assert!(p.pots.claim(&k10, "early", 1024).is_err());
    let summary = p.summary();
    let sealed = &summary["sealed"][&k10];
    assert_eq!(sealed["topup_tih"], 1024);
    assert_eq!(sealed["earned"][UNIT], 96);
    assert_eq!(sealed["mined"], false);

    // The top-up is paid for: 128 ehash = 4,096 TiH covers it; settled.
    h.ledger.credit_share(&r2, 1024.0 * 256.0).unwrap();
    pool.pays("q2", 32);
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10).unwrap();
    assert!(pot.settled && pot.covered);
    assert_eq!(pot.held()[UNIT], 128);
    assert_eq!(pot.tranches.len(), 2);

    // A pot settled before the check (as the live epoch 485 was): settled,
    // not checked, short. It is reopened and topped up.
    let mut legacy: Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("expired-ehash.json")).unwrap())
            .unwrap();
    let pot = legacy["pots"][&k10].as_object_mut().unwrap();
    pot.remove("covered");
    pot.remove("earned");
    pot.remove("topup_tih");
    pot.insert("owed_tih".into(), json!(4096 + 512));
    pot.insert("opened_tih".into(), json!(4096 + 512));
    std::fs::write(
        dir.path().join("expired-ehash.json"),
        serde_json::to_vec(&legacy).unwrap(),
    )
    .unwrap();
    let pots =
        hashu_mint::expired_pot::Pots::open(Some(dir.path().join("expired-ehash.json"))).unwrap();
    let pot = pots.get(&k10).unwrap();
    assert!(pot.settled && !pot.covered);
    assert_eq!(pot.earned[UNIT], 128, "counted from what it holds");
    let mut q = hashu_cli::expired::ExpiredPool::open(p.config.clone(), &SEED, dir.path()).unwrap();
    q.settle_after = Duration::ZERO;
    q.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = q.pots.get(&k10).unwrap();
    assert!(!pot.settled, "reopened");
    assert_eq!((pot.tranches.len(), pot.topup_tih), (3, 512));
    let r3: hashu_core::redemption::RedemptionId = pot.tranches[2].parse().unwrap();
    assert_eq!(h.ledger.get(&r3).unwrap().amount_tih, 512);

    // Mined, but the pool now gives no share scale: settled on the work
    // sent, as before.
    h.ledger.credit_share(&r3, 512.0 * 256.0).unwrap();
    *pool.scale.lock().unwrap() = Value::Null;
    q.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = q.pots.get(&k10).unwrap();
    assert!(pot.settled && pot.covered);
    drop(a);
}

/// A pot the pool never pays in full settles short: claims get full value
/// (TiH ÷ TiH per ehash) until its ehash runs out, then the epoch's other
/// vouchers convert 1:1 into the current epoch and are counted as rolled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_pot_pays_full_value_then_rolls_forward() {
    let pool = Pool::new();
    let server = pool_server(pool.clone()).await;
    let cfg = hashu_cli::expired::config(
        Some(&server.uri()),
        Some("stratum+tcp://pool.example:3333"),
        "hashu",
        true,
    )
    .unwrap()
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut p = hashu_cli::expired::ExpiredPool::open(cfg, &SEED, dir.path()).unwrap();
    p.settle_after = Duration::ZERO;
    // The pool counts as failed at the first pass without progress.
    p.stall_after = Duration::ZERO;
    let p = Arc::new(p);
    let _one = OPERATOR_LOCK.lock().await;
    hashu_cli::expired::set_operator(p.clone());
    let h = harness(p.clone()).await;
    h.sync().await;
    let k10 = h.active().to_string();
    let router = Router::new("default:3333", h.ledger.clone());
    let a = h.wallet().await;
    let b = h.wallet().await;
    let mut a_held = buy(&a, 2048).await;
    a_held.extend(buy(&a, 1024).await);
    let b_held = buy(&b, 1024).await;
    let c = h.wallet().await;
    let c_held = buy(&c, 1024).await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();

    let convert = |w: Wallet, inputs: cdk::nuts::Proofs, amount: u64| {
        let nonce = inputs[0].secret.to_string();
        let conv = move |amount: u64| {
            json!({"epoch": "auto", "amount_tih": amount, "nonce": nonce}).to_string()
        };
        let (http, url) = (h.http.clone(), h.url.clone());
        async move {
            let q = w
                .melt_quote(
                    PaymentMethod::Custom(EPOCH.into()),
                    conv(amount),
                    None,
                    None,
                )
                .await
                .unwrap();
            http.post(format!("{url}/v1/melt/epoch"))
                .json(&json!({"quote": q.id.to_string(), "inputs": inputs}))
                .send()
                .await
                .unwrap()
        }
    };

    // Epoch 11: epoch 10's 5,120 TiH are sealed and mined.
    h.epochs.set_clock(tip_in(11));
    h.sync().await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    // Being mined normally: holders wait for the ehash, no conversion.
    let r = convert(c.clone(), c_held.clone(), 1024).await;
    assert_eq!(r.status(), 400);
    assert_eq!(p.summary()["sealed"][&k10]["rolls_forward"], false);
    // A pass with no work delivered: mining has stalled (after zero
    // here). The operator is alerted; the vouchers still don't convert.
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert_eq!(p.stalled().map(|s| s.1), Some(STALL_WORK.to_string()));
    assert_eq!(p.summary()["stalled"]["why"], STALL_WORK);
    assert_eq!(p.summary()["sealed"][&k10]["rolls_forward"], false);
    let r = convert(c.clone(), c_held.clone(), 1024).await;
    assert_eq!(r.status(), 400);
    let pot = p.pots.get(&k10).unwrap();
    assert_eq!(
        (pot.owed_tih, pot.rolled_tih, pot.unclaimed_tih()),
        (5120, 0, 5120)
    );

    // The pool pays 80 ehash (2,560 TiH); the 2,560 TiH top-up earns
    // nothing: top-ups are spent, settled short.
    let r1 = pot.tranches[0].parse().unwrap();
    h.ledger.credit_share(&r1, 5120.0 * 256.0).unwrap();
    pool.pays("q1", 80);
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert!(p.stalled().is_none(), "work delivered again");
    assert!(p.summary()["stalled"].is_null());
    let pot = p.pots.get(&k10).unwrap();
    assert_eq!(pot.topup_tih, 2560);
    let r2 = pot.tranches[1].parse().unwrap();
    h.ledger.credit_share(&r2, 2560.0 * 256.0).unwrap();
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10).unwrap();
    assert!(pot.settled && pot.short, "{pot:?}");
    assert_eq!(pot.tih_per[UNIT], 32);
    assert_eq!(pot.claimable_tih(), 2560);
    assert!(!pot.rolling());
    // Full value: 1,024 TiH is 32 ehash, not a quarter of 80.
    assert_eq!(pot.share_of(1024)[UNIT], 32);
    assert!(hashu_mint::expired_pot::check_claim(&pot, 3072).is_err());
    let summary = p.summary();
    assert_eq!(summary["sealed"][&k10]["claimable_tih"], 2560);
    assert_eq!(summary["sealed"][&k10]["short"], true);
    assert_eq!(summary["sealed"][&k10]["tih_per"][UNIT], 32);

    // Ehash to claim now: the vouchers don't convert.
    let r = convert(b.clone(), b_held.clone(), 1024).await;
    assert_eq!(r.status(), 400);

    // Holder a spends all 3,072 TiH on the last 2,560 TiH of ehash: all
    // 80 ehash, and 512 TiH back 1:1 as change in the current epoch.
    let claim = json!({"epoch": 10, "amount_tih": 2560, "nonce": "a"}).to_string();
    let q = a
        .melt_quote(PaymentMethod::Custom("expired".into()), claim, None, None)
        .await
        .unwrap();
    let melt =
        |outputs: Value| json!({"quote": q.id.to_string(), "inputs": a_held, "outputs": outputs});
    // Without blank outputs the change would be lost: refused.
    let r = h
        .http
        .post(format!("{}/v1/melt/expired", h.url))
        .json(&melt(json!([])))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let current = h.active();
    assert_ne!(current.to_string(), k10);
    let blanks = cdk::nuts::PreMintSecrets::blank(current, Amount::from(512u64)).unwrap();
    let r = h
        .http
        .post(format!("{}/v1/melt/expired", h.url))
        .json(&melt(json!(blanks.blinded_messages())))
        .send()
        .await
        .unwrap();
    let body: Value = r.json().await.unwrap();
    let change: u64 = body["change"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"))
        .iter()
        .map(|c| c["amount"].as_u64().unwrap())
        .sum();
    assert_eq!(change, 512, "{body}");
    assert!(body["change"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["id"] == current.to_string()));
    let pot = p.pots.get(&k10).unwrap();
    assert!(pot.rolling());
    assert_eq!(pot.claimed_tih, 2560);
    // The change is counted rolled on the next pass.
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10).unwrap();
    assert_eq!((pot.rolled_tih, pot.unclaimed_tih()), (512, 2048));
    assert!(hashu_mint::expired_pot::check_claim(&pot, 1024)
        .unwrap_err()
        .contains("convert"));
    // A swap is still refused, and says to convert.
    let r = h
        .http
        .post(format!("{}/v1/swap", h.url))
        .json(&json!({"inputs": b_held, "outputs": []}))
        .send()
        .await
        .unwrap();
    let body: Value = r.json().await.unwrap();
    assert!(
        body["detail"].as_str().unwrap().contains("convert"),
        "{body}"
    );

    // Holders b and c convert their 1,024 TiH 1:1; the next pass counts
    // them rolled.
    let r = convert(b.clone(), b_held, 1024).await;
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    let r = convert(c.clone(), c_held, 1024).await;
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10).unwrap();
    assert_eq!((pot.rolled_tih, pot.owed_tih), (2560, 5120));
    assert_eq!(pot.unclaimed_tih(), 0);
    assert!(pot.settled);
    // A mined epoch can't be released: its ehash is claimable.
    assert!(p
        .release(10)
        .await
        .unwrap_err()
        .contains("nothing to release"));
    assert!(p.release(99).await.unwrap_err().contains("isn't sealed"));

    // Epoch 11's vouchers are being mined when no pool will take the work:
    // the operator releases the epoch. Holders claim the ehash it earned
    // first, at full value; the rest converts 1:1.
    let d = h.wallet().await;
    let d_held = buy(&d, 1024).await;
    let k11 = h.active().to_string();
    h.epochs.set_clock(tip_in(12));
    h.sync().await;
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k11).unwrap();
    let tranche = pot.tranches[0].parse().unwrap();
    assert_eq!(p.pots.active().as_deref(), Some(k11.as_str()));
    // The pool pays 16 ehash for it before it stops answering.
    pool.pays("q3", 16);
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert_eq!(p.pots.get(&k11).unwrap().held()[UNIT], 16);
    assert_eq!(p.pots.known_rates()[UNIT], 32);
    *pool.scale.lock().unwrap() = Value::Null;
    let r = convert(d.clone(), d_held.clone(), 1024).await;
    assert_eq!(r.status(), 400);
    p.release(11).await.unwrap();
    p.release(11).await.unwrap();
    let summary = p.summary();
    assert_eq!(summary["sealed"][&k11]["released"], true);
    assert_eq!(summary["sealed"][&k11]["rolls_forward"], false);
    assert_eq!(summary["sealed"][&k11]["claimable_tih"], 512);
    // Its tranche stops on the next pass.
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert_eq!(
        h.ledger.get(&tranche).unwrap().state,
        RedemptionState::Settled
    );
    assert_eq!(p.pots.active(), None);
    // Ehash to claim: no converting yet.
    let r = convert(d.clone(), d_held.clone(), 1024).await;
    assert_eq!(r.status(), 400);
    // d spends 1,024 TiH on the 16 ehash (512 TiH): 512 TiH back 1:1.
    let claim = json!({"epoch": 11, "amount_tih": 512, "nonce": "d"}).to_string();
    let q = d
        .melt_quote(PaymentMethod::Custom("expired".into()), claim, None, None)
        .await
        .unwrap();
    let blanks = cdk::nuts::PreMintSecrets::blank(h.active(), Amount::from(512u64)).unwrap();
    let r = h
        .http
        .post(format!("{}/v1/melt/expired", h.url))
        .json(&json!({"quote": q.id.to_string(), "inputs": d_held, "outputs": blanks.blinded_messages()}))
        .send()
        .await
        .unwrap();
    let body: Value = r.json().await.unwrap();
    let change: u64 = body["change"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"))
        .iter()
        .map(|c| c["amount"].as_u64().unwrap())
        .sum();
    assert_eq!(change, 512, "{body}");
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k11).unwrap();
    // Used up: the rest of epoch 11 (a's change, b's and c's conversions)
    // converts whenever its holders come.
    assert!(pot.rolls_forward());
    assert_eq!(
        (
            pot.claimed_tih,
            pot.rolled_tih,
            pot.owed_tih,
            pot.unclaimed_tih()
        ),
        (512, 512, 3584, 2560)
    );
}

/// The ehash reserve (#257): owed beyond the planned supply holds sales
/// and is mined into the pool's reserve; unpaid days count half; an epoch
/// that ends is seeded from the reserve before anything is mined for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gap_is_mined_into_the_reserve_and_seeds_the_next_pot() {
    let pool = Pool::new();
    let server = pool_server(pool.clone()).await;
    let cfg = hashu_cli::expired::config(
        Some(&server.uri()),
        Some("stratum+tcp://pool.example:3333"),
        "hashu",
        true,
    )
    .unwrap()
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut p = hashu_cli::expired::ExpiredPool::open(cfg, &SEED, dir.path()).unwrap();
    p.settle_after = Duration::ZERO;
    let p = Arc::new(p);
    let _one = OPERATOR_LOCK.lock().await;
    hashu_cli::expired::set_operator(p.clone());
    let h = harness(p.clone()).await;
    h.sync().await;
    let k10 = h.active();
    let router = Router::new("default:3333", h.ledger.clone());
    let capacity = hashu_mint::capacity::CapacityBook::new();
    capacity.set_limit(Some(false));

    // Owe 2,048 TiH more than the planned supply delivers.
    let supply: f64 = h
        .epochs
        .plan()
        .unwrap()
        .iter()
        .map(|r| r.capacity_tih)
        .sum();
    let owe = move |carried: f64| {
        Arc::new(move || PlanInput {
            supply: vec![Supply {
                ths: 1.0,
                hours_left: None,
            }],
            carried_tih: carried,
            horizon_hours: 168.0 + 3.0 * 336.0,
        })
    };
    h.epochs.set_plan_inputs(owe(supply + 2048.0));
    // Off: counted and published, nothing held.
    let s = hashu_cli::reserve::refresh(&h.epochs, &capacity, false)
        .await
        .unwrap();
    assert!(!s.selling_held);
    assert!((s.coverage.gap_tih - 2048.0).abs() < 1.0, "{s:?}");
    assert_eq!(hashu_cli::reserve::wanted_tih(), None);
    assert!(capacity.check(1024, 0).is_ok());
    // On: sales held, the gap wanted.
    let s = hashu_cli::reserve::refresh(&h.epochs, &capacity, true)
        .await
        .unwrap();
    assert!(s.selling_held);
    assert!((s.coverage.planned_supply_tih - supply).abs() < 1.0);
    assert!(capacity.check(1024, 0).is_err());
    assert!(h
        .epochs
        .reserve_check(11, 1024)
        .unwrap_err()
        .contains("holding sales"));
    let want = hashu_cli::reserve::wanted_tih().unwrap();
    assert!((2048..=2049).contains(&want), "{want}");
    let v = hashu_cli::reserve::view(true);
    assert_eq!(v["ready"], true);
    assert_eq!(v["planned_supply_note"], hashu_cli::reserve::PLAN_NOTE);
    assert_eq!(v["pools"][0], server.uri());

    // No expired epoch to mine: the mine opens its own redemption for the
    // gap into the pool. It owes no one.
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let r = p.pots.reserve();
    assert_eq!((r.tranches.len(), r.opened_tih), (1, want));
    let rid = r.tranches[0].parse().unwrap();
    assert_eq!(h.ledger.get(&rid).unwrap().worker_name, p.user);
    let owed = hashu_cli::operator::obligations_for(&h.mint, &h.ledger, None, Some(&h.epochs))
        .await
        .unwrap();
    assert!(owed.total_owed() < 1.0, "{}", owed.total_owed());
    // Mined; the pool pays 64 ehash (2,048 TiH) for it, filed in the
    // reserve. Its day isn't paid out yet: it counts half.
    h.ledger.credit_share(&rid, want as f64 * 256.0).unwrap();
    pool.pays("r1", 32);
    pool.pays("r2", 32);
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert_eq!(p.pots.reserve().held()[UNIT], 64);
    let s = hashu_cli::reserve::refresh(&h.epochs, &capacity, true)
        .await
        .unwrap();
    assert_eq!(s.coverage.reserve_full_tih, 2048.0);
    assert_eq!(s.coverage.reserve_tih, 1024.0);
    assert_eq!(s.holdings[0].stage.as_deref(), Some("mining"));
    assert!(s.selling_held);
    // Still a gap: another redemption.
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let r = p.pots.reserve();
    assert_eq!(r.tranches.len(), 2);
    let second = r.tranches[1].parse().unwrap();
    assert!(!h.ledger.get(&second).unwrap().is_finished());
    // The day is paid out: the reserve covers the gap, sales reopen and
    // the mine stops mining into the reserve.
    *pool.paid.lock().unwrap() = true;
    let s = hashu_cli::reserve::refresh(&h.epochs, &capacity, true)
        .await
        .unwrap();
    assert!(s.coverage.solvent, "{s:?}");
    assert!(!s.selling_held);
    assert!(capacity.check(1024, 0).is_ok());
    // (Epoch 11 is still full of what is owed, but no longer held.)
    let e11 = h.epochs.reserve_check(11, 1024).unwrap_err();
    assert!(!e11.contains("holding sales"), "{e11}");
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    assert!(h.ledger.get(&second).unwrap().is_finished());

    // Epoch 10 ends with 1,024 TiH unspent: its pot is seeded from the
    // reserve (one 32-ehash proof, 1,024 TiH) and nothing is mined for it.
    h.epochs.set_plan_inputs(owe(0.0));
    let w = h.wallet().await;
    buy(&w, 1024).await;
    h.epochs.set_clock(tip_in(11));
    h.sync().await;
    hashu_cli::reserve::refresh(&h.epochs, &capacity, true)
        .await
        .unwrap();
    p.tick(&h.mint, &h.epochs, &h.ledger, &router)
        .await
        .unwrap();
    let pot = p.pots.get(&k10.to_string()).unwrap();
    assert_eq!((pot.owed_tih, pot.seeded_tih), (1024, 1024));
    assert!(pot.tranches.is_empty());
    assert_eq!(pot.held()[UNIT], 32);
    assert_eq!(p.pots.reserve().held()[UNIT], 32);
    assert_eq!(p.pots.reserve().seeded[&10], 1024);
    for _ in 0..3 {
        if p.pots.get(&k10.to_string()).unwrap().settled {
            break;
        }
        p.tick(&h.mint, &h.epochs, &h.ledger, &router)
            .await
            .unwrap();
    }
    let pot = p.pots.get(&k10.to_string()).unwrap();
    assert!(pot.settled, "{pot:?}");
    assert_eq!(pot.share_of(1024)[UNIT], 32);

    // Leave nothing held for the other tests.
    hashu_cli::reserve::refresh(&h.epochs, &capacity, false)
        .await
        .unwrap();
    assert_eq!(hashu_cli::reserve::wanted_tih(), None);
}
