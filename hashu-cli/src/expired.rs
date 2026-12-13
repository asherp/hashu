//! Expired epochs mined into a designated pool (#228).
//!
//! Hashu promises an epoch voucher's hashrate if its redemption starts in
//! the voucher's epoch. With a designated pool configured (Hashpool first;
//! set by the operator at runtime, see [`apply`], or first from
//! `HASHU_EXPIRED_POOL_MINT` + `HASHU_EXPIRED_POOL_STRATUM`), what holders left unredeemed when an epoch ends is mined into
//! that pool on their behalf, and what the pool pays for it (Hashpool
//! ehash) is kept for them:
//!
//! - **Sealed.** Once the epoch ends, its keyset no longer swaps, converts
//!   1:1 or redeems as hashrate ([`sealed_refusal`]): its unspent TiH are
//!   the pool work now. The exception: when there is no ehash to pay
//!   them from (a short pot's ehash used up, or the pool failed, making no
//!   progress for [`POOL_FAILED_AFTER`]), its vouchers convert 1:1 into
//!   the current epoch. While an epoch is mined normally, holders wait.
//!   Epochs that ended before the pool was configured keep the 1:1
//!   conversion they were sold with, and so do epochs that end while the
//!   operator has the pool turned off. Turning it off never unseals an
//!   epoch already sealed: those are still mined and claimed.
//! - **Owed.** The keyset's unspent TiH: what the mine signed on it (and
//!   signed outside cdk, #126), minus every proof cdk recorded on it,
//!   spent or pending. A redemption that started in the epoch and stops
//!   later sends its change back on the epoch's keyset; that change is
//!   owed too, and is mined in a further tranche.
//! - **Mined.** The mine opens its own redemption for the owed TiH into
//!   the pool, worker `<key>.<worker>`, with the key derived from the
//!   mine's seed ([`hashu_mint::hashpool::derive_key`]) so the pool's
//!   new-key entry fee is paid once. Hashpool pays nothing for work more
//!   than four times a key's proven rate until the new rate has held for
//!   five minutes, so the mine caps its own redemptions at
//!   [`RAMP_FACTOR`] times the highest rate it has held for that long
//!   ([`Ramp`]). Before any rate is proven there is no cap: the first five
//!   minutes earn nothing anyway, and running them at full rate proves the
//!   full rate.
//! - **One at a time.** Pots take turns ([`Pots::take_turn`]): only one
//!   epoch is mined at once, oldest first, and the next starts once it has
//!   settled. Late change on an epoch already settled waits its turn.
//! - **Collected.** Every pass mints the key's share quotes at the pool's
//!   mint and files the ehash under the epoch being mined, so each pot
//!   holds exactly what its own work earned. The pot is settled
//!   [`SETTLE_AFTER`] after its last redemption finished, so late quotes
//!   land in it first.
//! - **Covered.** A pot settles only once the ehash the pool paid for it,
//!   counted as work at the pool's share scale, covers the TiH owed (to
//!   within one ehash). Work the pool didn't pay for (the new key's entry
//!   fee, rejected shares) is mined again into the same key in top-up
//!   tranches, at most [`hashu_mint::expired_pot::MAX_TOPUP_SHARE`] of
//!   what is owed. A pool that gives no share scale settles on the work
//!   sent. Pots settled before this check are reopened once and checked.
//!
//! Only the operator's mine does this; supplier mines keep 1:1 conversion.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use anyhow::{bail, Context};
use cdk::nuts::SecretKey;
use cdk::Mint;
use hashu_core::redemption::{Redemption, RedemptionLedger};
use hashu_mint::capacity::now_ms;
use hashu_mint::epoch::Epochs;
use hashu_mint::expired_pot::{coverage, Claim, Coverage, Pot, Pots};
use hashu_mint::hashpool;
use hashu_proxy::router::Router;
use serde_json::{json, Value};

/// How often the controller runs.
pub const TICK: Duration = Duration::from_secs(60);

/// Hashpool's gate span: a new key earns nothing for this long, and a new
/// rate is proven after holding this long.
pub const GATE: Duration = Duration::from_secs(5 * 60);

/// The mine's own redemptions stay under this many times the proven rate
/// (Hashpool's limit is four).
pub const RAMP_FACTOR: f64 = 3.0;

/// How long after an epoch's last redemption finished its pot settles.
pub const SETTLE_AFTER: Duration = Duration::from_secs(10 * 60);

/// How long mining sealed epochs into the pool may make no progress (no
/// work delivered, no ehash collected) before the operator is alerted.
/// Holders keep waiting: replacing a failed pool is the operator's job,
/// and releasing an epoch to 1:1 ([`ExpiredPool::release`]) their last
/// resort.
pub const POOL_STALLED_AFTER: Duration = Duration::from_secs(60 * 60);

/// Why a pass made no progress: the pool's mint doesn't answer.
pub const STALL_MINT: &str = "mint";
/// Why a pass made no progress: no work reached the pool (it may be down
/// or refusing it, or the mine's rigs may be idle).
pub const STALL_WORK: &str = "work";

/// Refusal code for spending a sealed epoch's vouchers.
pub const EXPIRED_EPOCH_CODE: u32 = 11098;

/// Most backup pools after the main one (a redemption's fallbacks).
pub const MAX_BACKUPS: usize = hashu_core::redemption::MAX_FALLBACK_POOLS;

/// The designated pool, as configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The pool's mint, where its shares are paid (e.g. Hashpool's).
    pub mint_url: String,
    /// The pool's stratum endpoint.
    pub stratum_url: String,
    /// Worker suffix after the key.
    pub worker: String,
    /// Backup ehash pools, in order: the mine's own redemption moves to
    /// the next healthy one while the one before is down (as wallets'
    /// backup pools do), with its own key at each pool's mint.
    pub backups: Vec<Backup>,
}

/// A backup ehash pool for expired epochs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    pub mint_url: String,
    pub stratum_url: String,
}

/// Check one pool's mint (http(s)) and stratum endpoint; the mint as
/// stored (no trailing slash).
fn check_pool(mint_url: &str, stratum_url: &str) -> Result<(String, String), String> {
    let mint_url = mint_url.trim();
    let stratum_url = stratum_url.trim();
    if mint_url.is_empty() || stratum_url.is_empty() {
        return Err("a designated pool needs both its mint URL and its stratum URL".into());
    }
    let http = mint_url.starts_with("https://") || mint_url.starts_with("http://");
    if !http || hashpool::normalize_mint_url(mint_url).is_err() {
        return Err(format!(
            "the pool's mint must be an http(s) URL, got {mint_url:?}"
        ));
    }
    if !hashu_mint::melt::is_routable_pool_url(stratum_url) {
        return Err(format!(
            "the pool's stratum must be stratum+tcp://host:port or stratum+ssl://host:port, got {stratum_url:?}"
        ));
    }
    Ok((
        mint_url.trim_end_matches('/').to_string(),
        stratum_url.to_string(),
    ))
}

/// Check backup pools as the operator gives them (`(mint, stratum)`, in
/// order): at most [`MAX_BACKUPS`], each an ehash pool other than `main`
/// and the others.
pub fn check_backups(main: &Config, backups: &[(String, String)]) -> Result<Config, String> {
    if backups.len() > MAX_BACKUPS {
        return Err(format!("at most {MAX_BACKUPS} backup pools"));
    }
    let mut out: Vec<Backup> = Vec::new();
    for (m, st) in backups {
        let (mint_url, stratum_url) = check_pool(m, st)?;
        if mint_url == main.mint_url || out.iter().any(|b| b.mint_url == mint_url) {
            return Err(format!("{mint_url} is listed twice: each pool once"));
        }
        out.push(Backup {
            mint_url,
            stratum_url,
        });
    }
    Ok(Config {
        backups: out,
        ..main.clone()
    })
}

/// Check a designated pool as the operator gives it: the pool's mint
/// (http(s)) and its stratum endpoint. The worker suffix is cut to what a
/// stratum username takes, [`hashpool::DEFAULT_WORKER`] if nothing is
/// left.
pub fn check(mint_url: &str, stratum_url: &str, worker: &str) -> Result<Config, String> {
    let (mint_url, stratum_url) = check_pool(mint_url, stratum_url)?;
    let worker: String = worker
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    let worker = if worker.is_empty() {
        hashpool::DEFAULT_WORKER.to_string()
    } else {
        worker
    };
    Ok(Config {
        mint_url,
        stratum_url,
        worker,
        backups: Vec::new(),
    })
}

/// Read the designated pool from the mine's settings: both URLs or
/// neither, and only with epochs on.
pub fn config(
    mint_url: Option<&str>,
    stratum_url: Option<&str>,
    worker: &str,
    epochs: bool,
) -> anyhow::Result<Option<Config>> {
    let mint_url = mint_url.map(str::trim).filter(|s| !s.is_empty());
    let stratum_url = stratum_url.map(str::trim).filter(|s| !s.is_empty());
    let (mint_url, stratum_url) = match (mint_url, stratum_url) {
        (None, None) => return Ok(None),
        (Some(m), Some(s)) => (m, s),
        (Some(_), None) => {
            bail!("HASHU_EXPIRED_POOL_MINT is set without HASHU_EXPIRED_POOL_STRATUM: set both, or neither")
        }
        (None, Some(_)) => {
            bail!("HASHU_EXPIRED_POOL_STRATUM is set without HASHU_EXPIRED_POOL_MINT: set both, or neither")
        }
    };
    if !epochs {
        bail!("a designated pool for expired epochs (HASHU_EXPIRED_POOL_*) needs epochs on (HASHU_EPOCHS=true)");
    }
    check(mint_url, stratum_url, worker)
        .map(Some)
        .map_err(|e| anyhow::anyhow!("HASHU_EXPIRED_POOL_*: {e}"))
}

/// The hashrate the mine's own redemptions have held, for the pool's
/// proven rate.
#[derive(Debug, Default)]
pub struct Ramp {
    /// (Unix ms, hashes delivered to the pool in total) per pass.
    samples: VecDeque<(u64, u128)>,
}

impl Ramp {
    /// Record `delivered` hashes at `at_ms`; the rate held over the last
    /// [`GATE`] when the samples span it and work flowed all along.
    pub fn observe(&mut self, at_ms: u64, delivered: u128) -> Option<f64> {
        if let Some(&(_, last)) = self.samples.back() {
            if delivered <= last {
                // Nothing delivered since the last pass: the pool sees a gap.
                self.samples.clear();
            }
        }
        self.samples.push_back((at_ms, delivered));
        let gate = GATE.as_millis() as u64;
        while self.samples.len() > 2 && at_ms - self.samples[1].0 >= gate {
            self.samples.pop_front();
        }
        let &(t0, h0) = self.samples.front()?;
        let span = at_ms.saturating_sub(t0);
        (span >= gate).then(|| (delivered - h0) as f64 / (span as f64 / 1000.0))
    }
}

/// The cap on the mine's own redemptions for proven rate `proven`.
pub fn cap_for(proven: f64) -> Option<f64> {
    (proven > 0.0).then_some(proven * RAMP_FACTOR)
}

/// The mine's designated pool: its client, key and pots.
pub struct ExpiredPool {
    pub config: Config,
    pub client: hashpool::Client,
    /// Stratum username: `<pubkey>.<worker>`.
    pub user: String,
    key: SecretKey,
    /// The mine's seed: its key at each pool's mint derives from it.
    seed: Vec<u8>,
    pub pots: Arc<Pots>,
    /// Each pool mint's own public key, once asked.
    mint_pubkeys: Mutex<std::collections::BTreeMap<String, String>>,
    /// The rate held, and the pool mint it was held at.
    ramp: Mutex<(Option<String>, Ramp)>,
    /// How long after the last redemption finished a pot settles
    /// ([`SETTLE_AFTER`]).
    pub settle_after: Duration,
    /// How long mining into the pool may make no progress before the
    /// operator is alerted ([`POOL_STALLED_AFTER`]).
    pub stall_after: Duration,
    /// Work delivered to the pool as of the last pass.
    last_delivered: Mutex<Option<u128>>,
    /// One claim payout at a time: each takes a unit's proofs out of a pot.
    /// Shared with the pool this one replaced, if the operator changed it.
    paying: Arc<tokio::sync::Mutex<()>>,
    /// Whether epochs that end are sealed into the pool. Off: the operator
    /// turned the pool off, and only epochs sealed before are still mined
    /// and claimed.
    sealing: AtomicBool,
}

impl std::fmt::Debug for ExpiredPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExpiredPool")
            .field("config", &self.config)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

static OPERATOR: RwLock<Option<Arc<ExpiredPool>>> = RwLock::new(None);

/// Make `p` the operator mine's designated pool.
pub fn set_operator(p: Arc<ExpiredPool>) {
    *OPERATOR.write().unwrap() = Some(p);
}

/// The operator mine's designated pool, when configured.
pub fn operator() -> Option<Arc<ExpiredPool>> {
    OPERATOR.read().unwrap().clone()
}

/// What the mine needs to set up a designated pool while it runs: its
/// seed (for the pool key) and its pots. Set once at startup, with epochs
/// on ([`init`]).
struct Runtime {
    seed: Vec<u8>,
    pots: Arc<Pots>,
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// Let the operator set a designated pool while the mine runs: with epochs
/// on, the mine keeps its pots in `pots` and derives the pool key from
/// `seed`.
pub fn init(seed: &[u8], pots: Arc<Pots>) {
    let _ = RUNTIME.set(Runtime {
        seed: seed.to_vec(),
        pots,
    });
}

/// Whether this mine can have a designated pool (epochs on).
pub fn available() -> bool {
    RUNTIME.get().is_some()
}

/// The pots this mine keeps, with epochs on.
pub fn pots() -> Option<Arc<Pots>> {
    RUNTIME.get().map(|r| r.pots.clone())
}

/// The pots holding the ehash reserve (#257): the designated pool's, or
/// with none set the mine's.
pub fn reserve_pots() -> Option<Arc<Pots>> {
    operator().map(|p| p.pots.clone()).or_else(pots)
}

/// Set the designated pool at startup: `config` as saved (or from the
/// environment), sealing new epochs when `on`. Off with sealed epochs still
/// owed, the pool stays set up for them, sealing nothing new.
pub fn start(config: Option<Config>, on: bool) -> anyhow::Result<()> {
    let Some(rt) = RUNTIME.get() else {
        return Ok(());
    };
    let Some(config) = config else {
        return Ok(());
    };
    if !on && rt.pots.all().is_empty() {
        return Ok(());
    }
    let p = ExpiredPool::with_pots(config, &rt.seed, rt.pots.clone(), None)?;
    p.set_sealing(on);
    set_operator(Arc::new(p));
    Ok(())
}

/// The operator turns the designated pool on (`Some`) or off (`None`)
/// while the mine runs.
///
/// - On after off: epochs that end from now on are sealed, starting with
///   the one running now; epochs that ended while off keep 1:1.
/// - Pools change freely: what is mining now finishes where it started,
///   ehash already held stays claimable at the mint it came from, and the
///   mine still collects from every pool mint it ever mined into.
/// - Off: nothing more is sealed. Sealed epochs still owed stay mined and
///   claimable at the pool they were sealed into.
pub fn apply(config: Option<Config>) -> Result<(), String> {
    let rt = RUNTIME
        .get()
        .ok_or("a designated pool for expired epochs needs epochs on (HASHU_EPOCHS=true)")?;
    let mut slot = OPERATOR.write().unwrap();
    let cur = slot.clone();
    let Some(config) = config else {
        if let Some(p) = cur {
            if rt.pots.all().is_empty() {
                *slot = None;
            } else {
                p.set_sealing(false);
            }
        }
        return Ok(());
    };
    let was_sealing = cur.as_ref().is_some_and(|p| p.sealing());
    let p = match cur {
        Some(p) if p.config == config => p,
        cur => {
            let p = ExpiredPool::with_pots(
                config,
                &rt.seed,
                rt.pots.clone(),
                cur.map(|p| p.paying.clone()),
            )
            .map_err(|e| e.to_string())?;
            Arc::new(p)
        }
    };
    p.set_sealing(true);
    if !was_sealing {
        rt.pots.restart_since();
    }
    *slot = Some(p);
    Ok(())
}

/// TiH of sealed epochs still in holders' hands (owed as pool work, so
/// not as vouchers in circulation).
pub fn sealed_unclaimed_tih() -> u64 {
    operator().map(|p| p.pots.unclaimed_tih()).unwrap_or(0)
}

/// Whether the vouchers from `ids` include sealed ones and none of those
/// has ehash to claim now: they convert 1:1 into the current epoch.
pub fn rolling_forward<'a>(ids: impl IntoIterator<Item = &'a str>) -> bool {
    operator().is_some_and(|p| p.pots.all_rolling(ids))
}

/// Why spending vouchers from `ids` is refused, if one is sealed.
pub fn sealed_refusal<'a>(ids: impl IntoIterator<Item = &'a str>) -> Option<(u64, String)> {
    let p = operator()?;
    p.refusal(ids)
}

impl ExpiredPool {
    /// Set up the pool for a mine with seed `seed` keeping its files in
    /// `data_dir`.
    pub fn open(config: Config, seed: &[u8], data_dir: &Path) -> anyhow::Result<Self> {
        let pots = Arc::new(Pots::open(Some(data_dir.join("expired-ehash.json")))?);
        Self::with_pots(config, seed, pots, None)
    }

    /// Set up the pool over `pots`, sharing `paying` with the pool it
    /// replaces.
    fn with_pots(
        config: Config,
        seed: &[u8],
        pots: Arc<Pots>,
        paying: Option<Arc<tokio::sync::Mutex<()>>>,
    ) -> anyhow::Result<Self> {
        let key = hashpool::derive_key(seed, &config.mint_url, 0).map_err(anyhow::Error::msg)?;
        let user = hashpool::stratum_user(&key, &config.worker);
        Ok(Self {
            client: hashpool::Client::new(&config.mint_url),
            config,
            user,
            key,
            seed: seed.to_vec(),
            pots,
            mint_pubkeys: Mutex::default(),
            ramp: Mutex::default(),
            settle_after: SETTLE_AFTER,
            stall_after: POOL_STALLED_AFTER,
            last_delivered: Mutex::default(),
            paying: paying.unwrap_or_default(),
            sealing: AtomicBool::new(true),
        })
    }

    /// Since when (Unix ms) and why mining into the pool has made no
    /// progress, once that has lasted [`Self::stall_after`]: the
    /// operator's alert.
    pub fn stalled(&self) -> Option<(u64, String)> {
        self.pots
            .stalled(now_ms(), self.stall_after.as_millis() as u64)
    }

    /// Release sealed epoch `epoch`: the operator's last resort when no
    /// ehash pool can mine it. Its mining stops on the next pass
    /// ([`Self::tick`] settles its open tranches) and it settles short:
    /// holders claim the ehash it already earned at full value, valued at
    /// each unit's share scale (read now, or as last read when its pool's
    /// mint is down), and what that doesn't cover converts 1:1 into the
    /// current epoch on demand.
    pub async fn release(&self, epoch: u64) -> Result<(), String> {
        let pot = self
            .pots
            .all()
            .into_values()
            .find(|p| p.epoch == epoch)
            .ok_or_else(|| format!("epoch {epoch} isn't sealed"))?;
        let mut rates = self.pots.known_rates();
        if !pot.settled && pot.available().keys().any(|u| !rates.contains_key(u)) {
            let fresh = self.unit_rates(&pot).await;
            self.pots.note_rates(&fresh);
            rates.extend(fresh);
        }
        let id = self.pots.release(epoch, &rates)?;
        let pot = self.pots.get(&id).expect("released pot exists");
        let unvalued: Vec<_> = pot
            .available()
            .into_keys()
            .filter(|u| !pot.tih_per.contains_key(u))
            .collect();
        tracing::warn!(epoch, keyset = %id, claimable_tih = pot.claimable_tih(), ?unvalued, "operator released an expired epoch: its ehash is claimed first, the rest converts 1:1");
        Ok(())
    }

    /// Whether epochs that end are sealed into the pool now.
    pub fn sealing(&self) -> bool {
        self.sealing.load(Ordering::Relaxed)
    }

    /// Seal epochs that end from now on (`true`), or stop sealing new ones.
    /// Turning it back on is [`apply`]'s job, which also restarts the
    /// first sealed epoch at the current one.
    pub fn set_sealing(&self, on: bool) {
        self.sealing.store(on, Ordering::Relaxed);
    }

    /// The epoch of sealed keyset `id`, if it is one.
    pub fn sealed_epoch(&self, id: &str) -> Option<u64> {
        self.pots.get(id).map(|p| p.epoch)
    }

    /// Why spending vouchers from `ids` is refused, if one is sealed.
    pub fn refusal<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> Option<(u64, String)> {
        let (id, epoch) = ids
            .into_iter()
            .find_map(|id| self.sealed_epoch(id).map(|e| (id, e)))?;
        if self.pots.get(id).is_some_and(|p| p.rolls_forward()) {
            return Some((
                epoch,
                format!(
                    "epoch {epoch} has ended and there is no ehash to pay it from: \
                     convert its vouchers 1:1 into the current epoch (method epoch)."
                ),
            ));
        }
        Some((
            epoch,
            format!(
                "epoch {epoch} has ended: its vouchers no longer redeem as hashrate or convert. \
                 Their hashes are being mined into the pool at {}, and holders get a share of what it pays.",
                self.config.mint_url
            ),
        ))
    }

    /// The pool's view for `GET /v1/hashu/epochs`: where expired epochs go
    /// and each sealed epoch's progress.
    pub fn summary(&self) -> Value {
        let pots: serde_json::Map<String, Value> = self
            .pots
            .all()
            .into_iter()
            .map(|(id, p)| (id, pot_json(&p)))
            .collect();
        let backups: Vec<Value> = self
            .config
            .backups
            .iter()
            .map(|b| json!({ "mint": b.mint_url, "stratum": b.stratum_url }))
            .collect();
        json!({
            "mint": self.config.mint_url,
            "stratum": self.config.stratum_url,
            "backups": backups,
            "sealing": self.sealing(),
            "since_epoch": self.pots.since(),
            "stalled": self.stalled().map(|(since, why)| json!({ "since_ms": since, "why": why })),
            "sealed": pots,
        })
    }

    /// The pools in order, main first: `(mint, stratum)`.
    pub fn pools(&self) -> Vec<(String, String)> {
        std::iter::once((
            self.config.mint_url.clone(),
            self.config.stratum_url.clone(),
        ))
        .chain(
            self.config
                .backups
                .iter()
                .map(|b| (b.mint_url.clone(), b.stratum_url.clone())),
        )
        .collect()
    }

    /// The mine's key at pool mint `mint`.
    fn key_at(&self, mint: &str) -> Result<SecretKey, String> {
        if mint == self.config.mint_url {
            return Ok(self.key.clone());
        }
        hashpool::derive_key(&self.seed, mint, 0)
    }

    /// The mine's stratum username at pool mint `mint`.
    pub fn user_at(&self, mint: &str) -> Result<String, String> {
        Ok(hashpool::stratum_user(
            &self.key_at(mint)?,
            &self.config.worker,
        ))
    }

    fn client_at(&self, mint: &str) -> hashpool::Client {
        if mint == self.config.mint_url {
            self.client.clone()
        } else {
            hashpool::Client::new(mint)
        }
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

    /// One pass: seal what expired, open redemptions for what is owed,
    /// cap their rate, collect ehash, settle pots.
    pub async fn tick(
        &self,
        mint: &Mint,
        epochs: &Epochs,
        ledger: &RedemptionLedger,
        router: &Router,
    ) -> anyhow::Result<()> {
        let Some(clock) = epochs.clock() else {
            return Ok(());
        };
        let current = clock.current();
        // Turned off: nothing new is sealed, but sealed epochs still count.
        let since = self.sealing().then(|| self.pots.since_epoch(current));
        let now = now_ms();

        // Seal and count every epoch that ended since the pool was set.
        let issued = mint.total_issued().await?;
        let dated = epochs.dated();
        for (id, epoch) in epochs.keysets() {
            if epoch >= current {
                continue;
            }
            let sealed = self.pots.get(&id).is_some();
            if !sealed && !since.is_some_and(|s| epoch >= s) {
                continue;
            }
            let kid: cdk::nuts::Id = id.parse().context("keyset id")?;
            let signed = issued.get(&kid).map(|a| u64::from(*a)).unwrap_or(0)
                + dated.get(&epoch).copied().unwrap_or(0);
            let (proofs, _) = mint
                .localstore()
                .get_proofs_by_keyset_id(&kid)
                .await
                .map_err(|e| anyhow::anyhow!("proofs of {id}: {e}"))?;
            let recorded: u64 = proofs.iter().map(|p| u64::from(p.amount)).sum();
            let unspent = signed.saturating_sub(recorded);
            match self.pots.get(&id) {
                None => {
                    self.pots.open_epoch(&id, epoch, unspent);
                    tracing::info!(epoch, keyset = %id, unspent_tih = unspent, "epoch ended: sealed, mining its unspent TiH into the designated pool");
                    self.seed_from_reserve(&id).await;
                }
                Some(p) => {
                    // What left holders' hands other than by a claim was
                    // converted forward 1:1.
                    let rolled = self
                        .pots
                        .count_rolled(&id, unspent)
                        .map_err(anyhow::Error::msg)?;
                    if rolled > p.rolled_tih {
                        tracing::info!(
                            epoch,
                            rolled_tih = rolled,
                            "expired vouchers rolled forward 1:1 (no ehash to claim for them)"
                        );
                    }
                    self.pots
                        .set_owed(&id, unspent + p.claimed_tih + rolled)
                        .map_err(anyhow::Error::msg)?
                }
            }
        }

        // Pots take turns: only the active one mines, so what the pool pays
        // meanwhile is that epoch's alone. Late change on an older epoch
        // waits until the one mining now has settled.
        let mut running = Vec::new();
        let mut delivered: u128 = 0;
        // The pool mint the work goes to now (the first running tranche's).
        let mut serving: Option<String> = None;
        // Released epochs aren't mined any more: stop their tranches.
        for (_, pot) in self.pots.all() {
            if !pot.released {
                continue;
            }
            for t in &pot.tranches {
                let Ok(rid) = t.parse() else { continue };
                if ledger.get(&rid).is_some_and(|r| !r.is_finished()) {
                    if let Err(e) = ledger.settle(&rid) {
                        tracing::warn!(redemption = %rid, error = %e, "stopping a released epoch's tranche failed");
                    }
                }
            }
        }
        // Pots settled before their pay was checked against what they owe
        // get checked (and topped up) in their turn.
        let reopened = self.pots.reopen_unchecked();
        if !reopened.is_empty() {
            tracing::info!(epochs = ?reopened, "checking settled expired epochs against what the pool paid");
        }
        let active = self.pots.take_turn();
        if let Some(id) = &active {
            let pot = self.pots.get(id).expect("the active pot exists");
            let to_open = pot
                .owed_tih
                .saturating_sub(pot.opened_tih)
                .saturating_sub(pot.seeded_tih);
            if to_open > 0 {
                let rid = self.open_tranche(ledger, id, &pot, to_open)?;
                self.pots
                    .add_tranche(id, &rid.to_string(), to_open)
                    .map_err(anyhow::Error::msg)?;
                tracing::info!(epoch = pot.epoch, redemption = %rid, tih = to_open, user = %self.user, "mining expired TiH into the designated pool");
            }
            let pot = self.pots.get(id).expect("the active pot exists");
            let mut all_done = true;
            for t in &pot.tranches {
                let Ok(rid) = t.parse() else { continue };
                match ledger.get(&rid) {
                    Some(r) => {
                        delivered += r.accumulated_hashes;
                        if !r.is_finished() {
                            all_done = false;
                            running.push(rid);
                            if serving.is_none() {
                                serving = self.serving_mint(&r, ledger.serving_pool(&rid));
                            }
                        }
                    }
                    None => all_done = false,
                }
            }
            let mined = match (all_done, pot.mined_ms) {
                (true, Some(t)) => Some(t),
                (true, None) => Some(now),
                (false, _) => None,
            };
            self.pots.set_mined(id, mined).map_err(anyhow::Error::msg)?;
        }

        // The ehash reserve (#257): with no expired epoch to mine, the gap
        // is mined into the reserve. An epoch's turn, or no gap, stops it.
        let reserve = self.pots.reserve();
        let want = if active.is_none() {
            crate::reserve::wanted_tih()
        } else {
            None
        };
        let mut reserve_running = Vec::new();
        let mut reserve_delivered: u128 = 0;
        let mut reserve_serving = None;
        for t in &reserve.tranches {
            let Ok(rid) = t.parse() else { continue };
            let Some(r) = ledger.get(&rid) else { continue };
            reserve_delivered += r.accumulated_hashes;
            if r.is_finished() {
                continue;
            }
            if want.is_none() {
                if let Err(e) = ledger.settle(&rid) {
                    tracing::warn!(redemption = %rid, error = %e, "stopping the reserve's redemption failed");
                }
                continue;
            }
            if reserve_serving.is_none() {
                reserve_serving = self.serving_mint(&r, ledger.serving_pool(&rid));
            }
            reserve_running.push(rid);
        }
        if let (Some(tih), true) = (want, reserve_running.is_empty()) {
            let rid = self.open_redemption(
                ledger,
                &format!("ehash-reserve:{}", reserve.tranches.len()),
                tih,
            )?;
            self.pots.add_reserve_tranche(&rid.to_string(), tih);
            tracing::info!(redemption = %rid, tih, user = %self.user, "mining the reserve's gap into the designated pool");
            reserve_running.push(rid);
        }
        if active.is_none() && !reserve_running.is_empty() {
            running = reserve_running;
            delivered = reserve_delivered;
            serving = reserve_serving;
        }

        // Hold each pool's proven rate: cap at a multiple of what held at
        // the pool the work goes to now. A switch to another pool starts
        // its rate afresh.
        let serving = serving.unwrap_or_else(|| self.config.mint_url.clone());
        if !running.is_empty() {
            let mut ramp = self.ramp.lock().unwrap();
            if ramp.0.as_deref() != Some(serving.as_str()) {
                *ramp = (Some(serving.clone()), Ramp::default());
            }
            if let Some(rate) = ramp.1.observe(now, delivered) {
                self.pots.raise_proven_at(&serving, rate);
            }
        }
        let cap =
            cap_for(self.pots.proven_hps_at(&serving)).map(|c| c / running.len().max(1) as f64);
        for rid in &running {
            router.set_rate_cap(*rid, cap);
        }

        // Collect, then settle what is mined and collected.
        let Some(id) = active else {
            self.pots.note_progress(None, now);
            *self.last_delivered.lock().unwrap() = None;
            // What the pool pays while no epoch mines is the reserve's,
            // once it has mined.
            if !self.pots.reserve().tranches.is_empty() {
                if let Err(e) = self.collect(None).await {
                    tracing::warn!(error = %e, "designated pool: collecting the reserve's ehash failed");
                }
            }
            return Ok(());
        };
        let collected = self.collect(Some(&id)).await;
        if let Err(e) = &collected {
            tracing::warn!(error = %e, "designated pool: collecting ehash failed");
        } else if let Some(pot) = self.pots.get(&id) {
            // Keep each unit's rate while its pool answers: a release must
            // value the ehash even when the pool's mint is down.
            let known = self.pots.known_rates();
            if pot.earned.keys().any(|u| !known.contains_key(u)) {
                let fresh = self.unit_rates(&pot).await;
                self.pots.note_rates(&fresh);
            }
        }
        // Progress: work flowing while a tranche runs, ehash collected
        // always. A stall that lasts `stall_after` alerts the operator.
        let stall = {
            let mut last = self.last_delivered.lock().unwrap();
            let flowing = last.is_none_or(|l| delivered > l);
            *last = Some(delivered);
            if collected.is_err() {
                Some(STALL_MINT)
            } else if !running.is_empty() && !flowing {
                Some(STALL_WORK)
            } else {
                None
            }
        };
        if let Some(why) = stall {
            if self
                .pots
                .stalled(now, self.stall_after.as_millis() as u64)
                .is_none()
            {
                tracing::debug!(why, "designated pool: no progress this pass");
            }
        }
        self.pots.note_progress(stall, now);
        let pot = self.pots.get(&id).expect("the active pot exists");
        let due = pot
            .mined_ms
            .is_some_and(|t| now.saturating_sub(t) >= self.settle_after.as_millis() as u64);
        if !(collected.is_ok() && due && pot.opened_tih + pot.seeded_tih >= pot.owed_tih) {
            return Ok(());
        }
        // Mined and collected: settle once the pool's pay covers what is
        // owed. Work it didn't pay for (a new key's entry fee, rejected
        // shares) is mined again first, into the same key.
        let rates = match self.rates(&pot).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(epoch = pot.epoch, error = %e, "designated pool: reading its share scale failed; settling waits");
                return Ok(());
            }
        };
        let earned = rates.as_ref().and_then(|r| earned_value(&pot, r));
        match coverage(pot.owed_tih, pot.topup_tih, earned) {
            Coverage::TopUp(short) => {
                let rid = self.open_tranche(ledger, &id, &pot, short)?;
                self.pots
                    .add_topup(&id, &rid.to_string(), short)
                    .map_err(anyhow::Error::msg)?;
                tracing::info!(epoch = pot.epoch, redemption = %rid, short_tih = short, earned_tih = ?earned.map(|e| e.0), owed_tih = pot.owed_tih, "the pool paid less than the epoch's owed work: mining the shortfall too");
                return Ok(());
            }
            Coverage::GiveUp(short) => {
                tracing::warn!(epoch = pot.epoch, short_tih = short, topup_tih = pot.topup_tih, "the pool still pays less than the epoch's owed work after top-ups; settling short: claims get full value until the ehash runs out, then the rest converts 1:1");
                self.pots
                    .settle_short(&id, rates.unwrap_or_default())
                    .map_err(anyhow::Error::msg)?;
                return Ok(());
            }
            Coverage::Unknown => {
                tracing::warn!(epoch = pot.epoch, "the pool's pay can't be counted as work (no ehash, or no share scale); settling on the work sent");
            }
            Coverage::Covered => {}
        }
        self.pots.settle(&id).map_err(anyhow::Error::msg)?;
        tracing::info!(epoch = pot.epoch, held = ?self.pots.get(&id).map(|p| p.held()), "expired epoch mined and collected: claims open");
        Ok(())
    }

    /// Open the mine's own redemption mining `tih` of pot `id`'s work into
    /// the pool (main first, backups as its fallbacks).
    fn open_tranche(
        &self,
        ledger: &RedemptionLedger,
        id: &str,
        pot: &Pot,
        tih: u64,
    ) -> anyhow::Result<hashu_core::redemption::RedemptionId> {
        self.open_redemption(
            ledger,
            &format!("expired-epoch:{id}:{}", pot.tranches.len()),
            tih,
        )
    }

    /// Open the mine's own redemption `label` mining `tih` into the pool
    /// (main first, backups as its fallbacks).
    fn open_redemption(
        &self,
        ledger: &RedemptionLedger,
        label: &str,
        tih: u64,
    ) -> anyhow::Result<hashu_core::redemption::RedemptionId> {
        let rid = hashu_mint::melt::redemption_id_for(label);
        let mut fallbacks = Vec::new();
        for b in &self.config.backups {
            fallbacks.push(hashu_core::redemption::PoolTarget {
                pool_url: b.stratum_url.clone(),
                worker_name: self.user_at(&b.mint_url).map_err(anyhow::Error::msg)?,
                worker_password: None,
            });
        }
        for (m, _) in self.pools() {
            self.pots.add_mined_mint(&m);
        }
        let r = Redemption::new(rid, tih, self.config.stratum_url.clone(), self.user.clone())
            .with_fallbacks(fallbacks);
        match ledger.open(r) {
            Ok(()) | Err(hashu_core::redemption::LedgerError::Duplicate(_)) => {}
            Err(e) => bail!("open the mine's own redemption into the pool: {e}"),
        }
        Ok(rid)
    }

    /// TiH per ehash of each unit `pot` was paid in, at its pool's share
    /// scale. `None` when a unit has no share scale there.
    /// Each of `pot`'s units' TiH per ehash its pool's mint states now; a
    /// unit whose mint doesn't answer, or doesn't list it, is left out.
    async fn unit_rates(&self, pot: &Pot) -> std::collections::BTreeMap<String, u64> {
        let mut scales: std::collections::BTreeMap<String, Option<Vec<hashpool::Epoch>>> =
            std::collections::BTreeMap::new();
        let mut out = std::collections::BTreeMap::new();
        for unit in pot.earned.keys() {
            let mint = self.unit_mint(pot, unit);
            if !scales.contains_key(&mint) {
                let epochs = self.client_at(&mint).epochs().await.ok();
                scales.insert(mint.clone(), epochs);
            }
            let rate = scales[&mint]
                .iter()
                .flatten()
                .find(|e| e.unit == *unit)
                .and_then(|e| hashpool::tih_per_ehash(e.share_scale));
            if let Some(rate) = rate {
                out.insert(unit.clone(), rate);
            }
        }
        out
    }

    async fn rates(
        &self,
        pot: &Pot,
    ) -> Result<Option<std::collections::BTreeMap<String, u64>>, String> {
        let mut scales: std::collections::BTreeMap<String, Vec<hashpool::Epoch>> =
            std::collections::BTreeMap::new();
        let mut out = std::collections::BTreeMap::new();
        for unit in pot.earned.keys() {
            let mint = self.unit_mint(pot, unit);
            if !scales.contains_key(&mint) {
                let epochs = self.client_at(&mint).epochs().await?;
                scales.insert(mint.clone(), epochs);
            }
            let rate = scales[&mint]
                .iter()
                .find(|e| e.unit == *unit)
                .and_then(|e| hashpool::tih_per_ehash(e.share_scale));
            let Some(rate) = rate else { return Ok(None) };
            out.insert(unit.clone(), rate);
        }
        Ok(Some(out))
    }

    /// The pool mint a tranche's hashrate goes to now: the pool at index
    /// `serving` of its own pools, matched by stratum URL to the pools
    /// configured.
    fn serving_mint(&self, r: &Redemption, serving: Option<usize>) -> Option<String> {
        let url = r.pools().get(serving?)?.pool_url.clone();
        self.pools()
            .into_iter()
            .find(|(_, st)| *st == url)
            .map(|(m, _)| m)
    }

    /// Mint every share quote the mine's keys have at every pool mint it
    /// mined into, and file them under `target`, the pot being mined (or
    /// with `None` the ehash reserve): one key per pool, but each epoch's
    /// ehash moves into its own pot as it is collected. Ehash earned while
    /// nothing is mining waits at the pool. A configured pool that doesn't
    /// answer fails the pass (the pot waits to settle); a pool no longer
    /// configured only logs.
    async fn collect(&self, target: Option<&str>) -> Result<u64, String> {
        let configured: Vec<String> = self.pools().into_iter().map(|(m, _)| m).collect();
        let mut mints = configured.clone();
        for m in self.pots.mined_mints() {
            if !mints.contains(&m) {
                mints.push(m);
            }
        }
        let mut got = 0;
        let mut failed = Vec::new();
        for m in mints {
            match self.collect_at(&m, target).await {
                Ok(n) => got += n,
                Err(e) if configured.contains(&m) => failed.push(format!("{m}: {e}")),
                Err(e) => {
                    tracing::warn!(mint = %m, error = %e, "collecting ehash from a former designated pool failed")
                }
            }
        }
        if got > 0 {
            tracing::info!(ehash = got, keyset = ?target, "collected ehash (no keyset: the reserve)");
        }
        if failed.is_empty() {
            Ok(got)
        } else {
            Err(failed.join("; "))
        }
    }

    async fn collect_at(&self, mint: &str, target: Option<&str>) -> Result<u64, String> {
        let key = self.key_at(mint)?;
        let client = self.client_at(mint);
        let mint_pubkey = self.mint_pubkey(mint).await?;
        let quotes = client.mintable_quotes(&key, &mint_pubkey).await?;
        let mut got = 0;
        for q in quotes {
            let proofs = client.mint(&q, q.mintable(), &key).await?;
            got += hashpool::total(&proofs);
            match target {
                Some(keyset) => self
                    .pots
                    .deposit_from(keyset, Some(mint), &q.unit, proofs)?,
                None => self.pots.deposit_reserve(mint, &q.unit, proofs),
            }
        }
        Ok(got)
    }

    /// Seed newly sealed `keyset`'s pot from the ehash reserve (#257): the
    /// reserve's ehash, at each unit's share scale, covers the epoch's
    /// owed work first, and only the rest is mined.
    async fn seed_from_reserve(&self, keyset: &str) {
        if self.pots.reserve().held().is_empty() {
            return;
        }
        let holdings = crate::reserve::holdings(&self.pots, Some(&self.config.mint_url)).await;
        let rates = crate::reserve::rates_of(&holdings);
        match self.pots.seed(keyset, &rates) {
            Ok(0) => {}
            Ok(tih) => {
                tracing::info!(
                    keyset,
                    seeded_tih = tih,
                    "expired epoch's pot seeded from the ehash reserve"
                )
            }
            Err(e) => tracing::warn!(keyset, error = %e, "seeding a pot from the reserve failed"),
        }
    }

    /// The pool mint `unit`'s ehash in `pot` is held at.
    fn unit_mint(&self, pot: &Pot, unit: &str) -> String {
        pot.unit_mints
            .get(unit)
            .cloned()
            .unwrap_or_else(|| self.config.mint_url.clone())
    }
}

impl ExpiredPool {
    /// Hand claim `id` its ehash: split each unit's share off at the pool
    /// and make it a token. A split that was under way (its answer lost)
    /// is finished first. Answers the claim with every token so far.
    pub async fn pay_claim(&self, id: &str) -> Result<Claim, String> {
        let _one = self.paying.lock().await;
        let (keyset, pot) = self.pots.find_claim(id).ok_or("unknown claim")?;
        let claim = pot.claims[id].clone();
        if let Some((unit, plan)) = &claim.inflight {
            let mint = self.unit_mint(&pot, unit);
            let parts = self.client_at(&mint).finish_split(plan).await?;
            self.finish(&keyset, id, &mint, unit, parts)?;
        }
        let claim = self.pots.find_claim(id).expect("found above").1.claims[id].clone();
        for (unit, share) in &claim.share {
            if claim.tokens.contains_key(unit) {
                continue;
            }
            let pot = self.pots.get(&keyset).expect("found above");
            let inputs = pot.units.get(unit).cloned().unwrap_or_default();
            let held = hashpool::total(&inputs);
            if held < *share {
                return Err(format!(
                    "the pot holds {held} of {unit}; the claim is owed {share}"
                ));
            }
            let mint = self.unit_mint(&pot, unit);
            let client = self.client_at(&mint);
            let plan = client.plan_split(inputs, &[*share, held - share]).await?;
            if !self.pots.begin_split(&keyset, id, unit, plan.clone())? {
                return Err("the pot changed; try again".into());
            }
            let parts = client.finish_split(&plan).await?;
            self.finish(&keyset, id, &mint, unit, parts)?;
        }
        Ok(self.pots.find_claim(id).expect("found above").1.claims[id].clone())
    }

    fn finish(
        &self,
        keyset: &str,
        id: &str,
        mint: &str,
        unit: &str,
        mut parts: Vec<cdk::nuts::Proofs>,
    ) -> Result<(), String> {
        let rest = parts.pop().unwrap_or_default();
        let mine = parts.pop().unwrap_or_default();
        let token = hashpool::token(mint, unit, mine)?;
        self.pots.finish_unit(keyset, id, unit, token, rest)
    }
}

/// The TiH `pot`'s pay stands for at `rates`, and the TiH in its largest
/// ehash. `None` when it was paid nothing.
fn earned_value(pot: &Pot, rates: &std::collections::BTreeMap<String, u64>) -> Option<(u64, u64)> {
    let (mut sum, mut per) = (0u64, 0u64);
    for (unit, n) in &pot.earned {
        let rate = *rates.get(unit)?;
        sum = sum.saturating_add(rate.saturating_mul(*n));
        per = per.max(rate);
    }
    (per > 0).then_some((sum, per))
}

fn pot_json(p: &Pot) -> Value {
    json!({
        "epoch": p.epoch,
        "owed_tih": p.owed_tih,
        "claimed_tih": p.claimed_tih,
        "mining_tih": p.opened_tih,
        "topup_tih": p.topup_tih,
        "short": p.short,
        "claimable_tih": p.claimable_tih(),
        "rolling": p.rolling(),
        "rolls_forward": p.rolls_forward(),
        "released": p.released,
        "rolled_tih": p.rolled_tih,
        "seeded_tih": p.seeded_tih,
        "tih_per": p.tih_per,
        "earned": p.earned,
        "mined": p.mined_ms.is_some(),
        "settled": p.settled,
        "ehash": p.held(),
        "pools": p.unit_mints,
    })
}

/// Run the designated pool, whichever the operator has set, every [`TICK`].
pub async fn run(
    mint: Arc<Mint>,
    epochs: Arc<Epochs>,
    ledger: Arc<RedemptionLedger>,
    router: Arc<Router>,
) {
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let Some(pool) = operator() else { continue };
        if let Err(e) = pool.tick(&mint, &epochs, &ledger, &router).await {
            tracing::error!(error = %e, "designated pool for expired epochs");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pool_is_both_urls_or_neither_and_needs_epochs() {
        let m = Some("https://mint.hashpool.dev/");
        let st = Some("stratum+tcp://stratum.hashpool.dev:34256");
        assert_eq!(config(None, None, "hashu", true).unwrap(), None);
        assert_eq!(config(Some(" "), None, "hashu", false).unwrap(), None);
        let c = config(m, st, " rig ", true).unwrap().unwrap();
        assert_eq!(c.mint_url, "https://mint.hashpool.dev");
        assert_eq!(c.worker, "rig");
        let e = config(m, None, "w", true).unwrap_err().to_string();
        assert!(e.contains("without HASHU_EXPIRED_POOL_STRATUM"), "{e}");
        let e = config(None, st, "w", true).unwrap_err().to_string();
        assert!(e.contains("without HASHU_EXPIRED_POOL_MINT"), "{e}");
        let e = config(m, st, "w", false).unwrap_err().to_string();
        assert!(e.contains("HASHU_EPOCHS"), "{e}");
        assert!(config(Some("ftp://x"), st, "w", true).is_err());
        assert!(config(Some("https://"), st, "w", true).is_err());
        assert!(config(m, Some("http://pool:1"), "w", true).is_err());
    }

    #[test]
    fn the_ramp_proves_a_rate_held_for_the_gate() {
        let gate = GATE.as_millis() as u64;
        let mut r = Ramp::default();
        assert_eq!(r.observe(0, 0), None);
        assert_eq!(r.observe(gate / 2, 1_000), None);
        // 2,000 hashes over the gate span: 2000 / 300 s.
        let rate = r.observe(gate, 2_000).unwrap();
        assert!((rate - 2_000.0 / 300.0).abs() < 1e-9);
        // The window slides.
        let rate = r.observe(gate + gate / 2, 2_600).unwrap();
        assert!((rate - 1_600.0 / 300.0).abs() < 1e-9);
        // A pass with nothing delivered is a gap: start over.
        assert_eq!(r.observe(2 * gate, 2_600), None);
        assert_eq!(cap_for(0.0), None);
        assert_eq!(cap_for(2.0), Some(2.0 * RAMP_FACTOR));
    }
}
