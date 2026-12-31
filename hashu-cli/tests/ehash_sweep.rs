//! Ehash sweeps end to end: redemptions to an ehash pool mined to the
//! mine's own key, the ehash passed on into outputs the redeemer's wallet
//! rebuilds and fetches from the pool (NUT-09 restore), locked to its key.
//! A Hashpool mint stand-in that really signs.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bitcoin::bip32::DerivationPath;
use cdk::nuts::nut02::KeySetVersion;
use cdk::nuts::{
    BlindSignature, BlindedMessage, CurrencyUnit, KeySet, MintKeySet, MintRequest, PublicKey,
    SecretKey,
};
use hashu_cli::sweep::{EhashSweep, SweepState};
use hashu_core::redemption::{Redemption, RedemptionId, RedemptionLedger};
use hashu_mint::hashpool;
use hashu_mint::melt::redemption_id_for;
use hashu_mint::sweep::{SweepRequest, Sweeper};
use hashu_proxy::router::Router;
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const SEED: [u8; 32] = [5u8; 32];
const POOL_URL: &str = "stratum+tcp://127.0.0.1:34256";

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
    refuses: Mutex<bool>,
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
            refuses: Mutex::new(false),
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
        ResponseTemplate::new(200)
            .set_body_json(json!({"epochs": [{"unit": UNIT, "share_scale": scale}]}))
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
/// has to restore the signatures. While the pool `refuses`, swaps fail
/// unsigned.
struct Swap(Arc<Pool>, Mutex<bool>);
impl Respond for Swap {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        if *self.0.refuses.lock().unwrap() {
            return ResponseTemplate::new(400).set_body_json(json!({"detail": "busy"}));
        }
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

/// Every proof unspent: a refused swap took nothing.
struct CheckState;
impl Respond for CheckState {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let b: Value = serde_json::from_slice(&req.body).unwrap();
        let states: Vec<Value> = b["Ys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|y| json!({"Y": y, "state": "UNSPENT"}))
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({ "states": states }))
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
        .and(path("/v1/checkstate"))
        .respond_with(CheckState)
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/restore"))
        .respond_with(Restore(pool.clone()))
        .mount(&s)
        .await;
    s
}

/// One TiH of credited work, as a share difficulty.
const TIH: f64 = 256.0;

struct Redeemer {
    key: SecretKey,
    worker: String,
    req: SweepRequest,
    secret: [u8; 32],
}

fn redeemer(mint: &str, secret: u8) -> Redeemer {
    let key = SecretKey::generate();
    Redeemer {
        worker: format!("{}.rig", hashpool::pubkey_hex(&key)),
        key,
        req: SweepRequest {
            mint: mint.into(),
            secret: hex::encode([secret; 32]),
        },
        secret: [secret; 32],
    }
}

fn sweeper(mint: &str, path: Option<std::path::PathBuf>) -> EhashSweep {
    let m = mint.to_string();
    let mut s = EhashSweep::open(&SEED, path, Arc::new(move || vec![m.clone()])).unwrap();
    s.settle_after = Duration::ZERO;
    s
}

/// Open redemption `label` of `tih` as the wallet's melt would.
fn open(
    s: &EhashSweep,
    ledger: &RedemptionLedger,
    r: &Redeemer,
    label: &str,
    tih: u64,
) -> RedemptionId {
    s.check(&r.req, POOL_URL, &r.worker).unwrap();
    let id = redemption_id_for(label);
    s.opened(id, &r.req, &r.worker);
    let worker = s.worker(&r.req.mint, &r.worker).unwrap();
    ledger
        .open(Redemption::new(id, tih, POOL_URL.into(), worker))
        .unwrap();
    id
}

/// What the wallet does: rebuild outputs `0..n` from its secret, fetch
/// their signatures from the pool, unblind them.
async fn fetch(pool: &Pool, mint: &str, r: &Redeemer, n: u32) -> cdk::nuts::Proofs {
    let holder = hashpool::pubkey_hex(&r.key);
    let outs: Vec<_> = (0..n)
        .map(|c| hashpool::sweep_output(&r.secret, &holder, c, 1, pool.keyset.id).unwrap())
        .collect();
    let body = json!({"outputs": outs.iter().map(|o| o.blinded.clone()).collect::<Vec<_>>()});
    let v: Value = reqwest::Client::new()
        .post(format!("{mint}/v1/restore"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let got: Vec<BlindedMessage> = serde_json::from_value(v["outputs"].clone()).unwrap();
    let sigs: Vec<BlindSignature> = serde_json::from_value(v["signatures"].clone()).unwrap();
    assert_eq!(got.len(), n as usize, "every output was signed");
    let mut proofs = Vec::new();
    for (o, s) in got.iter().zip(sigs) {
        let mine = outs
            .iter()
            .find(|x| x.blinded.blinded_secret == o.blinded_secret)
            .unwrap();
        let keys: cdk::nuts::Keys = pool.keyset.keys.clone().into();
        proofs.extend(
            cdk::dhke::construct_proofs(
                vec![s],
                vec![mine.r.clone()],
                vec![mine.secret.clone()],
                &keys,
            )
            .unwrap(),
        );
    }
    proofs
}

fn spendable_only_by(proofs: &cdk::nuts::Proofs, key: &SecretKey) {
    for p in proofs {
        let mut stolen = p.clone();
        stolen.sign_p2pk(SecretKey::generate()).unwrap();
        assert!(stolen.verify_p2pk().is_err(), "another key can't spend it");
        let mut q = p.clone();
        q.sign_p2pk(key.clone()).unwrap();
        q.verify_p2pk().unwrap();
    }
}

#[tokio::test]
async fn a_sweep_passes_on_its_ehash_and_mines_the_shortfall() {
    let pool = Pool::new();
    let server = pool_server(pool.clone()).await;
    let mint = server.uri();
    let ledger = RedemptionLedger::new();
    let s = sweeper(&mint, None);
    let r = redeemer(&mint, 1);
    let id = open(&s, &ledger, &r, "a", 2048);
    // The work is mined as the mine's sweep key, not the redeemer's.
    let worker = ledger.get(&id).unwrap().worker_name;
    assert!(worker.starts_with(&hashpool::pubkey_hex(&s.key_at(&mint).unwrap())));
    // The operator sees the same key, to give the pool if it lists keys.
    assert!(worker.starts_with(&s.pubkey_at(&mint).unwrap()));
    assert_eq!(s.pubkey_at("not a url"), None);
    assert!(worker.ends_with(".rig"));

    // Half the work lands; the pool pays for less of it (20 of 32 ehash).
    ledger.credit_share(&id, 1024.0 * TIH).unwrap();
    pool.pays("q1", 20);
    s.tick(&ledger, None).await;
    let j = s.json(&id, &ledger).unwrap();
    assert_eq!(j["owed_tih"], 1024);
    assert_eq!(j["paid_tih"], 640);
    assert_eq!(j["state"], "open");
    let n = j["outputs"].as_u64().unwrap() as u32;
    let proofs = fetch(&pool, &mint, &r, n).await;
    assert_eq!(hashpool::total(&proofs), 20);
    spendable_only_by(&proofs, &r.key);
    assert!(
        s.held().values().all(|u| u.is_empty()),
        "nothing left with the mine"
    );

    // The rest lands and the redemption completes; the pool pays 32 more.
    ledger.credit_share(&id, 1024.0 * TIH).unwrap();
    assert!(ledger.get(&id).unwrap().is_finished());
    pool.pays("q2", 32);
    s.tick(&ledger, None).await;
    let sw = s.get(&id).unwrap();
    assert_eq!(sw.paid_tih(), 52 * 32);
    // 12 ehash short: the mine mines it again into the same key.
    assert_eq!(sw.topups.len(), 1);
    let t: RedemptionId = sw.topups[0].parse().unwrap();
    let top = ledger.get(&t).unwrap();
    assert_eq!(top.amount_tih, 2048 - 52 * 32);
    assert_eq!(top.worker_name, worker);

    ledger.credit_share(&t, 384.0 * TIH).unwrap();
    pool.pays("q3", 12);
    s.tick(&ledger, None).await;
    let j = s.json(&id, &ledger).unwrap();
    assert_eq!(j["paid_tih"], 2048);
    assert_eq!(j["state"], "done");
    let n = j["outputs"].as_u64().unwrap() as u32;
    let proofs = fetch(&pool, &mint, &r, n).await;
    assert_eq!(hashpool::total(&proofs), 64, "the whole order, as ehash");
    spendable_only_by(&proofs, &r.key);
    assert!(j.get("secret").is_none());
}

#[tokio::test]
async fn sweeps_are_paid_oldest_first_and_a_pool_that_stops_paying_leaves_one_short() {
    let pool = Pool::new();
    let server = pool_server(pool.clone()).await;
    let mint = server.uri();
    let ledger = RedemptionLedger::new();
    let s = sweeper(&mint, None);
    let a = redeemer(&mint, 2);
    let b = redeemer(&mint, 3);
    let ia = open(&s, &ledger, &a, "old", 1024);
    std::thread::sleep(Duration::from_millis(5));
    let ib = open(&s, &ledger, &b, "new", 1024);
    ledger.credit_share(&ia, 1024.0 * TIH).unwrap();
    ledger.credit_share(&ib, 1024.0 * TIH).unwrap();
    // The pool pays for one order's work only.
    pool.pays("q1", 32);
    s.tick(&ledger, None).await;
    assert_eq!(s.get(&ia).unwrap().state, SweepState::Done);
    let sb = s.get(&ib).unwrap();
    assert_eq!(sb.paid_tih(), 0);
    assert_eq!(sb.topups.len(), 1);
    // The top-up is mined, but the pool pays nothing for it: short.
    let t: RedemptionId = sb.topups[0].parse().unwrap();
    ledger.credit_share(&t, 1024.0 * TIH).unwrap();
    s.tick(&ledger, None).await;
    let j = s.json(&ib, &ledger).unwrap();
    assert_eq!(j["state"], "short");
    assert_eq!(j["short_tih"], 1024);
}

#[tokio::test]
async fn a_refused_swap_gives_the_ehash_back_and_state_survives_a_restart() {
    let pool = Pool::new();
    let server = pool_server(pool.clone()).await;
    let mint = server.uri();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ehash-sweeps.json");
    let ledger = RedemptionLedger::new();
    let s = sweeper(&mint, Some(file.clone()));
    let r = redeemer(&mint, 4);
    let id = open(&s, &ledger, &r, "a", 2048);
    ledger.credit_share(&id, 1024.0 * TIH).unwrap();
    pool.pays("q1", 32);
    *pool.refuses.lock().unwrap() = true;
    s.tick(&ledger, None).await;
    assert_eq!(s.get(&id).unwrap().paid_tih(), 0);
    assert_eq!(
        s.held()[&hashpool::normalize_mint_url(&mint).unwrap()]
            .values()
            .sum::<u64>(),
        32
    );

    // Restarted: the sweep and the held ehash are still there; paid now.
    drop(s);
    let s = sweeper(&mint, Some(file));
    assert!(s.get(&id).is_some());
    *pool.refuses.lock().unwrap() = false;
    s.tick(&ledger, None).await;
    assert_eq!(s.get(&id).unwrap().paid_tih(), 1024);
}

#[tokio::test]
async fn only_listed_pools_and_their_own_stratum_are_swept() {
    let pool = Pool::new();
    let server = pool_server(pool.clone()).await;
    let mint = server.uri();
    let s = sweeper("https://mint.hashpool.dev", None);
    assert_eq!(s.mints(), vec!["https://mint.hashpool.dev".to_string()]);
    let r = redeemer("https://mint.hashpool.dev", 5);
    assert!(s
        .check(
            &r.req,
            "stratum+tcp://stratum.hashpool.dev:34256",
            &r.worker
        )
        .is_ok());
    assert!(s
        .check(
            &r.req,
            "stratum+tcp://stratum.elsewhere.dev:3333",
            &r.worker
        )
        .is_err());
    let other = redeemer(&mint, 6);
    assert!(s.check(&other.req, POOL_URL, &other.worker).is_err());
    assert!(s
        .check(&r.req, "stratum+tcp://stratum.hashpool.dev:1", "rig")
        .is_err());
    let own = format!(
        "{}.x",
        hashpool::pubkey_hex(&s.key_at("https://mint.hashpool.dev").unwrap())
    );
    assert!(s
        .check(&r.req, "stratum+tcp://stratum.hashpool.dev:1", &own)
        .is_err());
    // Its key is not the expired-epoch key.
    assert_ne!(
        s.key_at("https://mint.hashpool.dev").unwrap().public_key(),
        hashpool::derive_key(&SEED, "https://mint.hashpool.dev", 0)
            .unwrap()
            .public_key()
    );
}

#[tokio::test]
async fn running_sweeps_are_capped_at_a_multiple_of_the_proven_rate() {
    let pool = Pool::new();
    let server = pool_server(pool.clone()).await;
    let mint = server.uri();
    let ledger = Arc::new(RedemptionLedger::new());
    let router = Router::new("default:3333", ledger.clone());
    let s = sweeper(&mint, None);
    let r = redeemer(&mint, 7);
    let id = open(&s, &ledger, &r, "a", 1 << 20);
    s.tick(&ledger, Some(&router)).await;
    assert_eq!(router.rate_cap(&id), None, "no cap before a rate is proven");
}
