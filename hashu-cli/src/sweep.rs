//! Ehash sweeps (see [`hashu_mint::sweep`]): redemptions to an ehash pool
//! mined to the mine's own key there, the ehash passed on to the redeemer.
//!
//! Every [`TICK`] the sweeper:
//!
//! 1. collects the share quotes the pool credited to the sweep key at each
//!    pool mint it sweeps;
//! 2. pays each open sweep, oldest first, what its work is owed and not yet
//!    paid, in whole ehash at each unit's share scale: it swaps the ehash at
//!    the pool into outputs the redeemer's secret rebuilds, locked to the
//!    redeemer's key ([`hashpool::plan_sweep`]). The wallet fetches them from
//!    the pool (NUT-09 restore); the mine keeps no copy it can spend;
//! 3. covers what the pool didn't pay: once a sweep's work has all been
//!    delivered and [`SETTLE_AFTER`] has passed, a shortfall of a whole
//!    ehash or more is mined again, as the mine's own redemption into the
//!    same key. It stops after [`MAX_TOPUPS`], or when the pool paid nothing
//!    for the last top-up: the sweep is then `short`, for the operator to
//!    take up with the pool;
//! 4. holds the sweep key's rate under the pool's jump rule: work above a
//!    multiple of a key's proven rate earns nothing, so the sweeps' rigs are
//!    capped at [`crate::expired::cap_for`] the rate the key has held.
//!
//! The sweep key is child [`KEY_INDEX`] of the mine's per-mint Hashpool root:
//! not the expired-epoch key (child 0), whose collector would take the ehash.
//!
//! State lives in `ehash-sweeps.json` in the data dir: open sweeps, the
//! ehash collected and not yet passed on, the key's proven rate, and a swap
//! planned but not yet answered (finished on the next pass, or undone if the
//! pool never took its inputs).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cdk::nuts::{Proofs, SecretKey};
use hashu_core::denom::HASHES_PER_TIH;
use hashu_core::redemption::{Redemption, RedemptionId, RedemptionLedger};
use hashu_mint::hashpool::{self, normalize_mint_url, SplitPlan};
use hashu_mint::sweep::{holder_pubkey, host_of, same_site, worker_suffix, SweepRequest, Sweeper};
use hashu_proxy::router::Router;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::expired::{cap_for, Ramp};

/// How often the sweeper runs.
pub const TICK: Duration = Duration::from_secs(60);

/// How long after a sweep's work is all delivered its shortfall is mined
/// again: the pool's last quotes have landed by then.
pub const SETTLE_AFTER: Duration = Duration::from_secs(10 * 60);

/// Most top-ups one sweep gets before it is left short.
pub const MAX_TOPUPS: usize = 5;

/// The sweep key's BIP-32 child under the mine's per-mint root.
pub const KEY_INDEX: u32 = 1;

/// How long a sweep with no redemption in the ledger is kept.
const ORPHAN_AFTER_MS: u64 = 24 * 3600 * 1000;

/// How long a finished sweep stays listed, for the wallet to read.
const KEEP_DONE_MS: u64 = 90 * 24 * 3600 * 1000;

/// Where a sweep stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SweepState {
    /// Still mining, or still being paid.
    #[default]
    Open,
    /// Paid all its work is owed (within one ehash).
    Done,
    /// The pool didn't pay for all of it, and top-ups stopped.
    Short,
}

/// Ehash passed on to a sweep's redeemer in one swap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paid {
    pub unit: String,
    pub ehash: u64,
    /// TiH that ehash stands for, at the unit's share scale then.
    pub tih: u64,
    pub at_ms: u64,
    /// The sweep outputs it went into: counters `first..next`.
    pub first: u32,
    pub next: u32,
}

/// One redemption whose ehash is passed on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sweep {
    /// The pool's mint (normalized).
    pub mint: String,
    /// The redeemer's key at the pool (hex).
    pub holder: String,
    /// The redeemer's secret: its outputs follow from it.
    pub secret: String,
    /// What the mine mines the work as: `<sweep key>.<worker>`.
    pub worker: String,
    pub opened_ms: u64,
    /// The next sweep output's counter.
    #[serde(default)]
    pub counter: u32,
    #[serde(default)]
    pub paid: Vec<Paid>,
    /// The mine's own redemptions mining the shortfall, by id.
    #[serde(default)]
    pub topups: Vec<String>,
    /// Since when everything was delivered and the sweep still owed.
    #[serde(default)]
    pub idle_since_ms: Option<u64>,
    /// Ehash collected at the mint when the last top-up opened.
    #[serde(default)]
    pub collected_at_topup: Option<u64>,
    #[serde(default)]
    pub state: SweepState,
    /// When it became done or short.
    #[serde(default)]
    pub ended_ms: Option<u64>,
}

impl Sweep {
    pub fn paid_tih(&self) -> u64 {
        self.paid.iter().map(|p| p.tih).sum()
    }
}

/// A swap planned and saved, not yet answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    redemption: String,
    mint: String,
    unit: String,
    plan: SplitPlan,
    ehash: u64,
    tih_per: u64,
    next: u32,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Book {
    #[serde(default)]
    sweeps: BTreeMap<String, Sweep>,
    /// Ehash collected and not yet passed on, per mint and unit.
    #[serde(default)]
    held: BTreeMap<String, hashpool::ByUnit>,
    /// All ehash ever collected, per mint.
    #[serde(default)]
    collected: BTreeMap<String, u64>,
    /// The sweep key's proven rate (H/s), per mint.
    #[serde(default)]
    proven: BTreeMap<String, f64>,
    #[serde(default)]
    pending: Option<Pending>,
}

/// The pool mints sweeps may go to, as the operator has them now.
pub type MintsFn = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// The mine's sweeper.
pub struct EhashSweep {
    seed: Vec<u8>,
    path: Option<PathBuf>,
    book: Mutex<Book>,
    allowed: MintsFn,
    mint_pubkeys: Mutex<BTreeMap<String, String>>,
    ramps: Mutex<BTreeMap<String, Ramp>>,
    /// One pass at a time.
    busy: tokio::sync::Mutex<()>,
    pub settle_after: Duration,
}

impl std::fmt::Debug for EhashSweep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EhashSweep")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Whole TiH of `r`'s work mined as `worker`.
pub fn owed_tih(r: &Redemption, worker: &str) -> u64 {
    let h: u128 = r
        .pool_hashes
        .iter()
        .filter(|p| p.worker_name == worker)
        .map(|p| p.hashes)
        .sum();
    u64::try_from(h / HASHES_PER_TIH).unwrap_or(u64::MAX)
}

fn hashes_as(r: &Redemption, worker: &str) -> u128 {
    r.pool_hashes
        .iter()
        .filter(|p| p.worker_name == worker)
        .map(|p| p.hashes)
        .sum()
}

impl EhashSweep {
    /// The sweeper of the mine with `seed`, its state at `path` (`None`:
    /// memory only). Sweeps go only to the mints `allowed` lists.
    pub fn open(seed: &[u8], path: Option<PathBuf>, allowed: MintsFn) -> anyhow::Result<Self> {
        let book = match &path {
            Some(p) if p.exists() => serde_json::from_slice(&std::fs::read(p)?)?,
            _ => Book::default(),
        };
        Ok(Self {
            seed: seed.to_vec(),
            path,
            book: Mutex::new(book),
            allowed,
            mint_pubkeys: Mutex::default(),
            ramps: Mutex::default(),
            busy: tokio::sync::Mutex::new(()),
            settle_after: SETTLE_AFTER,
        })
    }

    /// [`Self::open`] at `ehash-sweeps.json` in `data_dir`.
    pub fn in_data_dir(seed: &[u8], data_dir: &Path, allowed: MintsFn) -> anyhow::Result<Self> {
        Self::open(seed, Some(data_dir.join("ehash-sweeps.json")), allowed)
    }

    fn save(&self, book: &Book) {
        let Some(p) = &self.path else { return };
        let tmp = p.with_extension("json.tmp");
        let res = serde_json::to_vec_pretty(book)
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(&tmp, b))
            .and_then(|()| std::fs::rename(&tmp, p));
        if let Err(e) = res {
            tracing::error!(path = %p.display(), error = %e, "saving the ehash sweeps failed");
        }
    }

    fn update<T>(&self, f: impl FnOnce(&mut Book) -> T) -> T {
        let mut book = self.book.lock().unwrap();
        let out = f(&mut book);
        self.save(&book);
        out
    }

    /// The sweep key at `mint`.
    pub fn key_at(&self, mint: &str) -> Result<SecretKey, String> {
        hashpool::derive_key(&self.seed, mint, KEY_INDEX)
    }

    /// The sweep key's public key at `mint`, hex: what the operator gives
    /// the pool if it lists trusted keys.
    pub fn pubkey_at(&self, mint: &str) -> Option<String> {
        self.key_at(mint).ok().map(|k| hashpool::pubkey_hex(&k))
    }

    /// Sweep of redemption `id`, if it is one.
    pub fn get(&self, id: &RedemptionId) -> Option<Sweep> {
        self.book
            .lock()
            .unwrap()
            .sweeps
            .get(&id.to_string())
            .cloned()
    }

    /// Ehash collected and not passed on yet, per mint and unit.
    pub fn held(&self) -> BTreeMap<String, BTreeMap<String, u64>> {
        self.book
            .lock()
            .unwrap()
            .held
            .iter()
            .map(|(m, by)| {
                (
                    m.clone(),
                    by.iter()
                        .map(|(u, p)| (u.clone(), hashpool::total(p)))
                        .filter(|(_, n)| *n > 0)
                        .collect(),
                )
            })
            .collect()
    }

    /// The sweep key's proven rate at `mint`, H/s (0 before any).
    pub fn proven_at(&self, mint: &str) -> f64 {
        self.book
            .lock()
            .unwrap()
            .proven
            .get(mint)
            .copied()
            .unwrap_or(0.0)
    }

    /// Redemption `id`'s sweep as the public redemption route shows it:
    /// never the secret.
    pub fn json(&self, id: &RedemptionId, ledger: &RedemptionLedger) -> Option<Value> {
        let s = self.get(id)?;
        let owed = ledger.get(id).map(|r| owed_tih(&r, &s.worker));
        let paid = s.paid_tih();
        Some(json!({
            "mint": s.mint,
            "holder": s.holder,
            "outputs": s.counter,
            "owed_tih": owed,
            "paid_tih": paid,
            "short_tih": owed.map(|o| o.saturating_sub(paid)),
            "paid": s.paid.iter().map(|p| json!({
                "unit": p.unit, "ehash": p.ehash, "tih": p.tih, "at_ms": p.at_ms,
                "first": p.first, "next": p.next,
            })).collect::<Vec<_>>(),
            "topups": s.topups.len(),
            "state": s.state,
        }))
    }

    fn client_at(&self, mint: &str) -> hashpool::Client {
        hashpool::Client::new(mint)
    }

    async fn mint_pubkey(&self, mint: &str) -> Result<String, String> {
        if let Some(k) = self.mint_pubkeys.lock().unwrap().get(mint).cloned() {
            return Ok(k);
        }
        let k = self.client_at(mint).pubkey().await?;
        self.mint_pubkeys
            .lock()
            .unwrap()
            .insert(mint.to_string(), k.clone());
        Ok(k)
    }

    /// One pass (see the module docs).
    pub async fn tick(&self, ledger: &RedemptionLedger, router: Option<&Router>) {
        let _one = self.busy.lock().await;
        let now = now_ms();
        if let Err(e) = self.finish_pending().await {
            tracing::warn!(error = %e, "ehash sweep: the last swap is still unanswered");
            return;
        }
        self.prune(ledger, now);

        // 1. Collect at every mint with open sweeps or ehash held.
        let mints: BTreeSet<String> = {
            let book = self.book.lock().unwrap();
            book.sweeps
                .values()
                .filter(|s| s.state == SweepState::Open)
                .map(|s| s.mint.clone())
                .chain(
                    book.held
                        .iter()
                        .filter(|(_, by)| by.values().any(|p| !p.is_empty()))
                        .map(|(m, _)| m.clone()),
                )
                .collect()
        };
        let mut rates: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
        for mint in &mints {
            if let Err(e) = self.collect_at(mint).await {
                tracing::warn!(mint = %mint, error = %e, "ehash sweep: collecting failed");
            }
            match self.client_at(mint).epochs().await {
                Ok(eps) => {
                    rates.insert(
                        mint.clone(),
                        eps.iter()
                            .filter_map(|e| {
                                Some((e.unit.clone(), hashpool::tih_per_ehash(e.share_scale)?))
                            })
                            .collect(),
                    );
                }
                Err(e) => {
                    tracing::warn!(mint = %mint, error = %e, "ehash sweep: reading share scales failed")
                }
            }
        }

        // 2. Pay open sweeps, oldest first.
        let mut open: Vec<(String, Sweep)> = {
            let book = self.book.lock().unwrap();
            book.sweeps
                .iter()
                .filter(|(_, s)| s.state == SweepState::Open)
                .map(|(k, s)| (k.clone(), s.clone()))
                .collect()
        };
        open.sort_by_key(|(_, s)| s.opened_ms);
        for (rid, _) in &open {
            if let Err(e) = self.pay(rid, ledger, &rates).await {
                tracing::warn!(redemption = %rid, error = %e, "ehash sweep: passing on ehash failed");
                if self.book.lock().unwrap().pending.is_some() {
                    return;
                }
            }
        }

        // 3. Top up or close what is all delivered.
        for (rid, _) in &open {
            self.settle(rid, ledger, &rates, now);
        }

        // 4. Hold each sweep key's rate.
        if let Some(router) = router {
            self.cap(ledger, router, now);
        }
    }

    fn prune(&self, ledger: &RedemptionLedger, now: u64) {
        self.update(|b| {
            b.sweeps.retain(|rid, s| {
                let known = rid
                    .parse::<RedemptionId>()
                    .ok()
                    .and_then(|id| ledger.get(&id))
                    .is_some();
                let orphan = !known && now.saturating_sub(s.opened_ms) > ORPHAN_AFTER_MS;
                let old = s
                    .ended_ms
                    .is_some_and(|t| now.saturating_sub(t) > KEEP_DONE_MS);
                !(orphan || old)
            })
        });
    }

    async fn collect_at(&self, mint: &str) -> Result<u64, String> {
        let key = self.key_at(mint)?;
        let client = self.client_at(mint);
        let mint_pubkey = self.mint_pubkey(mint).await?;
        let mut got = 0;
        for q in client.mintable_quotes(&key, &mint_pubkey).await? {
            let proofs = client.mint(&q, q.mintable(), &key).await?;
            let n = hashpool::total(&proofs);
            got += n;
            self.update(|b| {
                b.held
                    .entry(mint.to_string())
                    .or_default()
                    .entry(q.unit.clone())
                    .or_default()
                    .extend(proofs);
                *b.collected.entry(mint.to_string()).or_default() += n;
            });
        }
        if got > 0 {
            tracing::info!(mint = %mint, ehash = got, "ehash sweep: collected");
        }
        Ok(got)
    }

    /// Pass on to sweep `rid` what its work is owed and not yet paid.
    async fn pay(
        &self,
        rid: &str,
        ledger: &RedemptionLedger,
        rates: &BTreeMap<String, BTreeMap<String, u64>>,
    ) -> Result<(), String> {
        let Some(sweep) = self.book.lock().unwrap().sweeps.get(rid).cloned() else {
            return Ok(());
        };
        let Some(r) = rid
            .parse::<RedemptionId>()
            .ok()
            .and_then(|id| ledger.get(&id))
        else {
            return Ok(());
        };
        let Some(rates) = rates.get(&sweep.mint) else {
            return Ok(());
        };
        let mut need = owed_tih(&r, &sweep.worker).saturating_sub(sweep.paid_tih());
        let held: Vec<(String, u64)> = {
            let book = self.book.lock().unwrap();
            book.held
                .get(&sweep.mint)
                .map(|by| {
                    by.iter()
                        .map(|(u, p)| (u.clone(), hashpool::total(p)))
                        .collect()
                })
                .unwrap_or_default()
        };
        let seed = SweepRequest {
            mint: sweep.mint.clone(),
            secret: sweep.secret.clone(),
        }
        .seed()
        .ok_or("bad sweep secret")?;
        for (unit, have) in held {
            let Some(&rate) = rates.get(&unit) else {
                continue;
            };
            let n = have.min(need / rate.max(1));
            if n == 0 {
                continue;
            }
            let client = self.client_at(&sweep.mint);
            let keyset = client.keyset(&unit).await?;
            let counter = self.book.lock().unwrap().sweeps[rid].counter;
            let inputs: Proofs = self.book.lock().unwrap().held[&sweep.mint][&unit].clone();
            let fee = (keyset.input_fee_ppk * inputs.len() as u64).div_ceil(1000);
            let n = n.min(have.saturating_sub(fee));
            if n == 0 {
                continue;
            }
            let (plan, next) =
                hashpool::plan_sweep(inputs, &keyset, n, &seed, &sweep.holder, counter)?;
            self.update(|b| {
                b.held
                    .get_mut(&sweep.mint)
                    .expect("held at this mint")
                    .remove(&unit);
                b.pending = Some(Pending {
                    redemption: rid.to_string(),
                    mint: sweep.mint.clone(),
                    unit: unit.clone(),
                    plan,
                    ehash: n,
                    tih_per: rate,
                    next,
                });
            });
            self.finish_pending().await?;
            need = need.saturating_sub(n * rate);
        }
        Ok(())
    }

    /// Send the saved swap, or get its answer back (restore); undo it if
    /// the pool never took its inputs.
    async fn finish_pending(&self) -> Result<(), String> {
        let Some(p) = self.book.lock().unwrap().pending.clone() else {
            return Ok(());
        };
        let client = self.client_at(&p.mint);
        match client.finish_split(&p.plan).await {
            Ok(parts) => {
                let change = parts.into_iter().nth(1).unwrap_or_default();
                self.update(|b| {
                    b.pending = None;
                    b.held
                        .entry(p.mint.clone())
                        .or_default()
                        .entry(p.unit.clone())
                        .or_default()
                        .extend(change);
                    if let Some(s) = b.sweeps.get_mut(&p.redemption) {
                        s.paid.push(Paid {
                            unit: p.unit.clone(),
                            ehash: p.ehash,
                            tih: p.ehash * p.tih_per,
                            at_ms: now_ms(),
                            first: s.counter,
                            next: p.next,
                        });
                        s.counter = p.next;
                    }
                });
                tracing::info!(redemption = %p.redemption, ehash = p.ehash, unit = %p.unit, "ehash sweep: passed on");
                Ok(())
            }
            Err(e) => {
                if client.all_unspent(&p.plan.inputs).await == Ok(true) {
                    // Never taken: the ehash is still the mine's.
                    self.update(|b| {
                        b.pending = None;
                        b.held
                            .entry(p.mint.clone())
                            .or_default()
                            .entry(p.unit.clone())
                            .or_default()
                            .extend(p.plan.inputs.clone());
                    });
                }
                Err(e)
            }
        }
    }

    /// Top up or close sweep `rid` once its work is all delivered.
    fn settle(
        &self,
        rid: &str,
        ledger: &RedemptionLedger,
        rates: &BTreeMap<String, BTreeMap<String, u64>>,
        now: u64,
    ) {
        let Some(sweep) = self.book.lock().unwrap().sweeps.get(rid).cloned() else {
            return;
        };
        let Some(r) = rid
            .parse::<RedemptionId>()
            .ok()
            .and_then(|id| ledger.get(&id))
        else {
            return;
        };
        let running = !r.is_finished()
            || sweep.topups.iter().any(|t| {
                t.parse::<RedemptionId>()
                    .ok()
                    .and_then(|id| ledger.get(&id))
                    .is_some_and(|t| !t.is_finished())
            });
        if running {
            if sweep.idle_since_ms.is_some() {
                self.update(|b| b.sweeps.get_mut(rid).map(|s| s.idle_since_ms = None));
            }
            return;
        }
        let Some(least) = rates
            .get(&sweep.mint)
            .and_then(|r| r.values().min().copied())
        else {
            return;
        };
        let owed = owed_tih(&r, &sweep.worker);
        let short = owed.saturating_sub(sweep.paid_tih());
        if short < least {
            self.update(|b| {
                if let Some(s) = b.sweeps.get_mut(rid) {
                    s.state = SweepState::Done;
                    s.ended_ms = Some(now);
                }
            });
            tracing::info!(redemption = %rid, paid_tih = sweep.paid_tih(), owed_tih = owed, "ehash sweep: paid in full");
            return;
        }
        let since = sweep.idle_since_ms.unwrap_or(now);
        if sweep.idle_since_ms.is_none() {
            self.update(|b| b.sweeps.get_mut(rid).map(|s| s.idle_since_ms = Some(now)));
        }
        if now.saturating_sub(since) < self.settle_after.as_millis() as u64 {
            return;
        }
        let collected = self
            .book
            .lock()
            .unwrap()
            .collected
            .get(&sweep.mint)
            .copied()
            .unwrap_or(0);
        let paid_since = sweep.collected_at_topup.is_none_or(|at| collected > at);
        if sweep.topups.len() >= MAX_TOPUPS || !paid_since {
            self.update(|b| {
                if let Some(s) = b.sweeps.get_mut(rid) {
                    s.state = SweepState::Short;
                    s.ended_ms = Some(now);
                }
            });
            tracing::warn!(redemption = %rid, mint = %sweep.mint, short_tih = short, topups = sweep.topups.len(), "ehash sweep: the pool didn't pay for this work; take it up with the pool");
            return;
        }
        let label = format!("ehash-sweep:{rid}:{}", sweep.topups.len());
        let tid = hashu_mint::melt::redemption_id_for(&label);
        let t = Redemption::new(tid, short, r.pool_url.clone(), sweep.worker.clone());
        match ledger.open(t) {
            Ok(()) | Err(hashu_core::redemption::LedgerError::Duplicate(_)) => {}
            Err(e) => {
                tracing::warn!(redemption = %rid, error = %e, "ehash sweep: opening a top-up failed");
                return;
            }
        }
        self.update(|b| {
            if let Some(s) = b.sweeps.get_mut(rid) {
                s.topups.push(tid.to_string());
                s.collected_at_topup = Some(collected);
                s.idle_since_ms = None;
            }
        });
        tracing::info!(redemption = %rid, topup = %tid, short_tih = short, "ehash sweep: the pool paid less than the work: mining the shortfall too");
    }

    /// Cap the rigs on each mint's running sweeps at a multiple of the rate
    /// the sweep key has held there.
    fn cap(&self, ledger: &RedemptionLedger, router: &Router, now: u64) {
        let sweeps: Vec<(String, Sweep)> = self
            .book
            .lock()
            .unwrap()
            .sweeps
            .iter()
            .map(|(k, s)| (k.clone(), s.clone()))
            .collect();
        let mut by_mint: BTreeMap<String, (u128, Vec<RedemptionId>)> = BTreeMap::new();
        for (rid, s) in &sweeps {
            let e = by_mint.entry(s.mint.clone()).or_default();
            let ids = std::iter::once(rid)
                .chain(&s.topups)
                .filter_map(|t| t.parse::<RedemptionId>().ok());
            for id in ids {
                let Some(r) = ledger.get(&id) else { continue };
                e.0 += hashes_as(&r, &s.worker);
                if !r.is_finished() {
                    e.1.push(id);
                }
            }
        }
        for (mint, (delivered, running)) in by_mint {
            if running.is_empty() {
                continue;
            }
            let rate = self
                .ramps
                .lock()
                .unwrap()
                .entry(mint.clone())
                .or_default()
                .observe(now, delivered);
            if let Some(rate) = rate {
                self.update(|b| {
                    let p = b.proven.entry(mint.clone()).or_default();
                    if rate > *p {
                        *p = rate;
                    }
                });
            }
            let cap = cap_for(self.proven_at(&mint)).map(|c| c / running.len() as f64);
            for id in running {
                router.set_rate_cap(id, cap);
            }
        }
    }
}

impl Sweeper for EhashSweep {
    fn mints(&self) -> Vec<String> {
        let mut out: Vec<String> = (self.allowed)()
            .iter()
            .filter_map(|m| normalize_mint_url(m).ok())
            .collect();
        out.dedup();
        out
    }

    fn check(&self, req: &SweepRequest, pool_url: &str, worker_name: &str) -> Result<(), String> {
        let mint = normalize_mint_url(&req.mint)?;
        if !self.mints().contains(&mint) {
            return Err(format!("this mine doesn't pass on ehash from {mint}"));
        }
        let (Some(a), Some(b)) = (host_of(&mint), host_of(pool_url)) else {
            return Err("ehash_sweep: no host".into());
        };
        if !same_site(&a, &b) {
            return Err(format!("ehash_sweep: {pool_url} isn't {mint}'s pool"));
        }
        let holder = holder_pubkey(worker_name).ok_or("ehash_sweep needs <pubkey>.<worker>")?;
        if holder == hashpool::pubkey_hex(&self.key_at(&mint)?) {
            return Err("ehash_sweep: that is the mine's own key".into());
        }
        Ok(())
    }

    fn worker(&self, mint: &str, worker_name: &str) -> Result<String, String> {
        let key = self.key_at(&normalize_mint_url(mint)?)?;
        Ok(hashpool::stratum_user(
            &key,
            worker_suffix(worker_name).unwrap_or(hashpool::DEFAULT_WORKER),
        ))
    }

    fn opened(&self, id: RedemptionId, req: &SweepRequest, worker_name: &str) {
        let (Ok(mint), Some(holder), Ok(worker)) = (
            normalize_mint_url(&req.mint),
            holder_pubkey(worker_name),
            self.worker(&req.mint, worker_name),
        ) else {
            return;
        };
        self.update(|b| {
            b.sweeps.entry(id.to_string()).or_insert_with(|| Sweep {
                mint,
                holder,
                secret: req.secret.clone(),
                worker,
                opened_ms: now_ms(),
                counter: 0,
                paid: Vec::new(),
                topups: Vec::new(),
                idle_since_ms: None,
                collected_at_topup: None,
                state: SweepState::Open,
                ended_ms: None,
            });
        });
    }
}

static INSTALLED: std::sync::OnceLock<Arc<EhashSweep>> = std::sync::OnceLock::new();

/// Make `sweep` the mine's sweeper, for the routes (once per process).
pub fn install(sweep: Arc<EhashSweep>) {
    let _ = INSTALLED.set(sweep);
}

/// The mine's sweeper, once installed.
pub fn installed() -> Option<&'static Arc<EhashSweep>> {
    INSTALLED.get()
}

/// Run `sweep` every [`TICK`].
pub async fn run(sweep: Arc<EhashSweep>, ledger: Arc<RedemptionLedger>, router: Arc<Router>) {
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        sweep.tick(&ledger, Some(&router)).await;
    }
}
