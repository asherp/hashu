//! Priming redeemers' new Hashpool keys (see [`hashu_core::prime`]).
//!
//! A wallet redeeming to an ehash pool the mine knows (its designated pool
//! for expired epochs, or a backup of it) may send the key's quote-lookup
//! signature at that pool's mint. The mine checks the signature and asks
//! the pool's mint for the key's quotes: none means the pool never
//! credited the key, so the mine primes it, paying for its first five
//! minutes there with rigs adding up to [`max_hps`] of its budget.
//!
//! So that opening many new keys can't burn the mine's hashrate, only an
//! order at least as big as the budget is primed (the mine never spends
//! more priming than the order paid for), and at most [`daily_max`] keys
//! are primed in any 24 hours.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hashu_core::prime::{Prime, GATE_MS};
use hashu_core::redemption::HASHES_PER_TIH;
use hashu_mint::hashpool;
use hashu_mint::melt::{PrimeAsk, PrimeCheck};
use serde_json::{json, Value};

use crate::expired;

/// Most work (TiH) the mine spends priming one key, by default: 2 PiH,
/// about 1.7 sats at 848 msat/PiH.
pub const DEFAULT_BUDGET_TIH: u64 = 2048;

static BUDGET: AtomicU64 = AtomicU64::new(DEFAULT_BUDGET_TIH);

/// Set the priming budget (`HASHU_PRIME_BUDGET_TIH`; 0 turns priming off).
pub fn set_budget(tih: u64) {
    BUDGET.store(tih, Ordering::Relaxed);
}

/// The priming budget, TiH.
pub fn budget() -> u64 {
    BUDGET.load(Ordering::Relaxed)
}

/// Most keys primed in any 24 hours, by default (about 41 sats at the
/// default budget and 848 msat/PiH).
pub const DEFAULT_DAILY_MAX: u64 = 24;

static DAILY_MAX: AtomicU64 = AtomicU64::new(DEFAULT_DAILY_MAX);

/// Set the most keys primed in any 24 hours (`HASHU_PRIME_DAILY_MAX`).
pub fn set_daily_max(n: u64) {
    DAILY_MAX.store(n, Ordering::Relaxed);
}

/// The most keys primed in any 24 hours.
pub fn daily_max() -> u64 {
    DAILY_MAX.load(Ordering::Relaxed)
}

const DAY_MS: u64 = 86_400_000;

/// When (unix ms) keys were primed in the last 24 hours.
#[derive(Debug, Default)]
pub struct Quota(VecDeque<u64>);

impl Quota {
    fn trim(&mut self, now_ms: u64) {
        while self
            .0
            .front()
            .is_some_and(|t| now_ms.saturating_sub(*t) >= DAY_MS)
        {
            self.0.pop_front();
        }
    }

    /// Whether another key may be primed now, under `max` a day.
    pub fn open(&mut self, now_ms: u64, max: u64) -> bool {
        self.trim(now_ms);
        (self.0.len() as u64) < max
    }

    /// Count a key primed now, if `max` allows: whether it did.
    pub fn take(&mut self, now_ms: u64, max: u64) -> bool {
        let ok = self.open(now_ms, max);
        if ok {
            self.0.push_back(now_ms);
        }
        ok
    }
}

static QUOTA: Mutex<Quota> = Mutex::new(Quota(VecDeque::new()));

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// [`info_json`] for the operator's designated pool as set now.
pub fn info() -> Value {
    let pool = expired::operator();
    info_json(pool.as_ref().map(|p| &p.config), budget())
}

/// The priming rate (hashes/s) that spends `budget_tih` over the gate.
pub fn max_hps(budget_tih: u64) -> u64 {
    let hashes = u128::from(budget_tih) * HASHES_PER_TIH;
    u64::try_from(hashes * 1000 / u128::from(GATE_MS)).unwrap_or(u64::MAX)
}

/// The host of a stratum URL, lowercased.
fn host(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let hostport = rest.split('/').next()?;
    let host = match hostport.rsplit_once(':') {
        Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => hostport,
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// The mint of the ehash pool at `pool_url` among `cfg`'s pools, matched by
/// host.
pub fn mint_for(cfg: &expired::Config, pool_url: &str) -> Option<String> {
    let want = host(pool_url)?;
    std::iter::once((&cfg.stratum_url, &cfg.mint_url))
        .chain(cfg.backups.iter().map(|b| (&b.stratum_url, &b.mint_url)))
        .find(|(s, _)| host(s).as_deref() == Some(want.as_str()))
        .map(|(_, m)| m.clone())
}

/// Whether to prime `ask`'s key, given the pools in `cfg`: the priming if
/// the order is at least `budget_tih`, its key is new at its pool's mint,
/// and fewer than `max` keys were primed in the last 24 hours (`quota`).
pub async fn decide(
    cfg: &expired::Config,
    ask: PrimeAsk,
    budget_tih: u64,
    max: u64,
    quota: &Mutex<Quota>,
) -> Option<Prime> {
    let lock = || {
        quota
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    if ask.amount_tih < budget_tih {
        return None;
    }
    let mint = mint_for(cfg, &ask.pool_url)?;
    let key = hashpool::username_key(&ask.worker_name)?;
    if !lock().open(now_ms(), max) {
        tracing::info!(pool = %ask.pool_url, %key, "new pool key not primed: daily limit reached");
        return None;
    }
    match hashpool::Client::new(&mint)
        .key_has_quotes(&key, &ask.signature)
        .await
    {
        Ok(false) => {
            if !lock().take(now_ms(), max) {
                return None;
            }
            tracing::info!(pool = %ask.pool_url, %key, "priming a new pool key");
            Some(Prime::new(
                ask.pool_url,
                ask.worker_name,
                max_hps(budget_tih),
            ))
        }
        Ok(true) => None,
        Err(e) => {
            tracing::warn!(pool = %ask.pool_url, error = %e, "pool key check failed: not primed");
            None
        }
    }
}

/// The melter's check: the operator's designated pool and its backups, as
/// set now.
pub fn check() -> PrimeCheck {
    Arc::new(move |ask| {
        Box::pin(async move {
            let budget_tih = budget();
            if budget_tih == 0 {
                return None;
            }
            let pool = expired::operator()?;
            decide(&pool.config, ask, budget_tih, daily_max(), &QUOTA).await
        })
    })
}

/// What `/checkout/api/info` says about priming: null without a pool to
/// prime for. Wallets send `pool_key_signature` only to pools on `pools`.
pub fn info_json(cfg: Option<&expired::Config>, budget_tih: u64) -> Value {
    let Some(cfg) = cfg.filter(|_| budget_tih > 0) else {
        return Value::Null;
    };
    let pools: Vec<String> = std::iter::once(&cfg.stratum_url)
        .chain(cfg.backups.iter().map(|b| &b.stratum_url))
        .filter_map(|s| host(s))
        .collect();
    json!({
        "pools": pools,
        "gate_s": GATE_MS / 1000,
        "max_hs": max_hps(budget_tih),
        "cap_factor": hashu_core::prime::CAP_FACTOR,
        "min_tih": budget_tih,
    })
}

/// A primed redemption's priming, for its status: `started_ms` when the
/// key's gate started (null before its first share), `primed_ms` once its
/// work counts (null until then), `mine_tih` the work the pool didn't pay
/// (the mine's cost), `max_hs` the priming rate and `cap_hs` the most the
/// redemption takes now.
pub fn status_json(p: &Prime) -> Value {
    let started = p.trial.as_ref().map(|t| t.start_ms);
    let primed = p
        .proven
        .as_ref()
        .map(|q| q.at_ms + hashu_core::prime::GATE_MARGIN_MS);
    json!({
        "gate_s": GATE_MS / 1000,
        "started_ms": started.or_else(|| primed.map(|t| t.saturating_sub(GATE_MS + hashu_core::prime::GATE_MARGIN_MS))),
        "primed_ms": primed,
        "mine_tih": p.unpaid_hashes as f64 / HASHES_PER_TIH as f64,
        "max_hs": p.max_hps,
        "cap_hs": p.cap_hps(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdk::nuts::SecretKey;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn fresh() -> Mutex<Quota> {
        Mutex::new(Quota::default())
    }

    const MINT_PUB: &str = "02ffeeddccbbaa99887766554433221100ffeeddccbbaa998877665544332211";

    fn cfg(mint: &str) -> expired::Config {
        let main = expired::check(mint, "stratum+tcp://stratum.hashpool.dev:34256", "w").unwrap();
        expired::check_backups(
            &main,
            &[(
                "https://mint.other.example".into(),
                "stratum+ssl://Other.Example.:443".into(),
            )],
        )
        .unwrap()
    }

    #[test]
    fn the_budget_sets_the_priming_rate() {
        // 2 PiH over 5 minutes: about 7.5 TH/s.
        assert_eq!(max_hps(DEFAULT_BUDGET_TIH), 7_505_999_378_950);
        assert_eq!(max_hps(0), 0);
    }

    #[test]
    fn status_shows_the_gate_and_the_mines_cost() {
        let mut p = Prime::new("p".into(), "w".into(), 8);
        let v = status_json(&p);
        assert!(v["started_ms"].is_null() && v["primed_ms"].is_null());
        let h = HASHES_PER_TIH * 60;
        p.judge(1_000, h);
        assert_eq!(status_json(&p)["started_ms"], 1_000);
        p.judge(1_000 + GATE_MS, h);
        let v = status_json(&p);
        assert_eq!(
            v["primed_ms"],
            1_000 + GATE_MS + hashu_core::prime::GATE_MARGIN_MS
        );
        assert_eq!(v["started_ms"], 1_000);
        assert_eq!(v["mine_tih"], 120.0);
        assert_eq!(v["gate_s"], 300);
    }

    #[test]
    fn pools_are_matched_by_host() {
        let c = cfg("https://mint.hashpool.dev");
        assert_eq!(
            mint_for(&c, "stratum+ssl://STRATUM.hashpool.dev:4443").as_deref(),
            Some("https://mint.hashpool.dev")
        );
        assert_eq!(
            mint_for(&c, "stratum+tcp://other.example:1").as_deref(),
            Some("https://mint.other.example")
        );
        assert_eq!(mint_for(&c, "stratum+tcp://braiins.com:3333"), None);
        assert_eq!(
            host("stratum2+tcp://h.example/key"),
            Some("h.example".into())
        );
        assert_eq!(host("stratum+tcp://:1"), None);
        let info = info_json(Some(&c), DEFAULT_BUDGET_TIH);
        assert_eq!(
            info["pools"],
            json!(["stratum.hashpool.dev", "other.example"])
        );
        assert_eq!(info["gate_s"], 300);
        assert!(info_json(Some(&c), 0).is_null());
        assert!(info_json(None, 1).is_null());
    }

    async fn mint(quotes: Value) -> MockServer {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"pubkey": MINT_PUB})))
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/mint/quote/pubkey"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "quotes": quotes })))
            .mount(&s)
            .await;
        s
    }

    fn ask(key: &SecretKey, pool: &str) -> PrimeAsk {
        PrimeAsk {
            pool_url: pool.into(),
            worker_name: format!("{}.rig", hashpool::pubkey_hex(key)),
            amount_tih: DEFAULT_BUDGET_TIH,
            signature: hashpool::lookup_signature(key, MINT_PUB).unwrap(),
        }
    }

    #[tokio::test]
    async fn a_key_with_no_quotes_is_primed_and_one_with_quotes_is_not() {
        let key = SecretKey::generate();
        let pool = "stratum+tcp://stratum.hashpool.dev:34256";
        let new = mint(json!([])).await;
        let p = decide(
            &cfg(&new.uri()),
            ask(&key, pool),
            DEFAULT_BUDGET_TIH,
            9,
            &fresh(),
        )
        .await
        .unwrap();
        assert_eq!(p.pool_url, pool);
        assert_eq!(p.max_hps, max_hps(DEFAULT_BUDGET_TIH));
        let known = mint(json!([{"quote": "q1"}])).await;
        assert!(decide(&cfg(&known.uri()), ask(&key, pool), 1, 9, &fresh())
            .await
            .is_none());
        // Another pool: not primed.
        assert!(decide(
            &cfg(&new.uri()),
            ask(&key, "stratum+tcp://x.example:1"),
            1,
            9,
            &fresh()
        )
        .await
        .is_none());
    }

    #[tokio::test]
    async fn a_signature_that_isnt_the_keys_primes_nothing() {
        let key = SecretKey::generate();
        let other = SecretKey::generate();
        let pool = "stratum+tcp://stratum.hashpool.dev:34256";
        let new = mint(json!([])).await;
        let mut a = ask(&key, pool);
        a.signature = hashpool::lookup_signature(&other, MINT_PUB).unwrap();
        assert!(decide(&cfg(&new.uri()), a, 1, 9, &fresh()).await.is_none());
        // Not a key in the worker name.
        let mut a = ask(&key, pool);
        a.worker_name = "bob.rig".into();
        assert!(decide(&cfg(&new.uri()), a, 1, 9, &fresh()).await.is_none());
        // A mint that doesn't answer.
        let c = cfg("http://127.0.0.1:9");
        assert!(decide(&c, ask(&key, pool), 1, 9, &fresh()).await.is_none());
        // No designated pool, or priming off: the check primes nothing.
        assert!(check()(ask(&key, pool)).await.is_none());
        assert!(info().is_null());
        set_budget(0);
        assert!(check()(ask(&key, pool)).await.is_none());
        set_budget(DEFAULT_BUDGET_TIH);
        assert_eq!(budget(), DEFAULT_BUDGET_TIH);
    }

    #[tokio::test]
    async fn small_orders_and_keys_past_the_daily_limit_are_not_primed() {
        let pool = "stratum+tcp://stratum.hashpool.dev:34256";
        let new = mint(json!([])).await;
        let c = cfg(&new.uri());
        let key = SecretKey::generate();
        // Smaller than what priming costs.
        let mut a = ask(&key, pool);
        a.amount_tih = DEFAULT_BUDGET_TIH - 1;
        assert!(decide(&c, a, DEFAULT_BUDGET_TIH, 9, &fresh())
            .await
            .is_none());
        // Two a day: the third new key waits.
        let q = fresh();
        for _ in 0..2 {
            let k = SecretKey::generate();
            assert!(decide(&c, ask(&k, pool), 1, 2, &q).await.is_some());
        }
        let k = SecretKey::generate();
        assert!(decide(&c, ask(&k, pool), 1, 2, &q).await.is_none());
    }

    #[test]
    fn the_quota_counts_the_last_24_hours() {
        let mut q = Quota::default();
        assert!(q.take(0, 2));
        assert!(q.take(1000, 2));
        assert!(!q.take(2000, 2));
        assert!(!q.open(DAY_MS - 1, 2));
        // The first falls out of the window.
        assert!(q.take(DAY_MS, 2));
        assert!(!q.take(DAY_MS, 2));
        assert!(!q.take(0, 0));
        set_daily_max(3);
        assert_eq!(daily_max(), 3);
        set_daily_max(DEFAULT_DAILY_MAX);
    }
}
