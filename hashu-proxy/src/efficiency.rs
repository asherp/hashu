//! Operator-stated rig efficiency, and the energy behind delivered work.
//!
//! The proxy measures work (accepted share difficulty) but never power, so
//! a mine can only report energy if its operator states each rig's
//! efficiency. [`RigEfficiency`] holds that statement: a map from worker
//! name (the rig's `mining.authorize` user, as the router labels it) to
//! J/TH, where TH is 10^12 hashes. A rig missing from the map has no
//! efficiency: nothing is assumed for it, and any figure it would feed
//! into is null rather than estimated.
//!
//! A rig may also state its own efficiency in its password (see
//! [`crate::home::rig_efficiency`]), recorded by [`RigEfficiency::report`]:
//! `jth=17.5` (J/TH) or `w=3250` (watts, turned into J/TH with the rig's
//! measured hashrate). The operator's figure for a worker wins over what
//! its rig states; with neither, the rig has none.
//!
//! Two figures come out of it:
//!
//! - **Current efficiency** ([`RigEfficiency::current`]): the mine's
//!   J/TH right now, weighted by each rig's measured hashrate (total
//!   watts / total TH/s). It prices an unredeemed balance as potential
//!   energy: those hashes are not mined yet, so the best a wallet can say
//!   is what they would take at today's rigs. Null unless every rig with
//!   a measured rate has a stated efficiency.
//! - **Delivered efficiency** per redemption ([`RigEfficiency::delivered`]):
//!   each credited share adds its hashes × the efficiency stated for its
//!   rig *at the time*, so the work at the redeemer's pool carries the
//!   efficiency of the rigs that actually mined it, and a later change to
//!   the map doesn't rewrite history. Null if any share came from a rig
//!   with no stated efficiency.
//!
//! Per-redemption totals are journaled (one cumulative line per share,
//! compacted on open) so they survive a restart alongside the ledger.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use hashu_core::journal::Journal;
use hashu_core::redemption::RedemptionId;
use serde::{Deserialize, Serialize};

/// Efficiencies the operator may state, J/TH. Wide on purpose: it only
/// rejects typos (0, negative, a W figure typed as J/TH), not machines.
pub const J_PER_TH_RANGE: std::ops::RangeInclusive<f64> = 0.1..=1000.0;
/// Watts a rig may state for itself (`w=`): again only rejects typos.
pub const WATTS_RANGE: std::ops::RangeInclusive<f64> = 0.1..=10_000_000.0;
/// Most rigs the map holds.
pub const MAX_RIGS: usize = 1000;
/// Longest worker name accepted.
pub const MAX_WORKER_LEN: usize = 256;

/// Hashes in one TH (the unit J/TH counts in).
const HASHES_PER_TH: f64 = 1e12;

/// What a rig states for itself in its password.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stated {
    /// `jth=`: joules per TH.
    JPerTh(f64),
    /// `w=`: the rig's draw in watts; J/TH follows from its measured rate.
    Watts(f64),
}

impl Stated {
    /// Whether the value is in range ([`J_PER_TH_RANGE`], [`WATTS_RANGE`]).
    pub fn valid(&self) -> bool {
        match *self {
            Stated::JPerTh(j) => j.is_finite() && J_PER_TH_RANGE.contains(&j),
            Stated::Watts(w) => w.is_finite() && WATTS_RANGE.contains(&w),
        }
    }

    /// J/TH at `rate_hs` (hashes/s): a `w=` figure needs a measured rate.
    pub fn j_per_th(&self, rate_hs: Option<f64>) -> Option<f64> {
        match *self {
            Stated::JPerTh(j) => Some(j),
            Stated::Watts(w) => rate_hs
                .filter(|r| r.is_finite() && *r > 0.0)
                .map(|r| w / (r / HASHES_PER_TH)),
        }
    }
}

/// Energy behind the work credited to one redemption.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Delivered {
    /// Hashes from rigs with a stated efficiency.
    pub stated_hashes: f64,
    /// Joules behind `stated_hashes`, each share at its rig's J/TH then.
    pub joules: f64,
    /// Hashes from rigs with none.
    pub unstated_hashes: f64,
}

impl Delivered {
    /// Every credited hash came from a rig with a stated efficiency.
    pub fn complete(&self) -> bool {
        self.unstated_hashes == 0.0 && self.stated_hashes > 0.0
    }

    /// J/TH of the delivered work; `None` unless [`Self::complete`].
    pub fn j_per_th(&self) -> Option<f64> {
        self.complete()
            .then_some(self.joules / (self.stated_hashes / HASHES_PER_TH))
    }

    /// Joules behind the delivered work; `None` unless [`Self::complete`].
    pub fn joules(&self) -> Option<f64> {
        self.complete().then_some(self.joules)
    }
}

/// The mine's efficiency right now (see [`RigEfficiency::current`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Current {
    /// Hashrate-weighted J/TH; `None` unless every measured rig has a
    /// stated efficiency (and at least one rig is measured).
    pub j_per_th: Option<f64>,
    /// Watts drawn at that efficiency and `hashrate_hs`; `None` with it.
    pub watts: Option<f64>,
    /// Summed measured hashrate of the rigs counted, hashes/s.
    pub hashrate_hs: f64,
    /// Rigs with a measured rate.
    pub rigs: usize,
    /// How many of them have a stated efficiency.
    pub rigs_stated: usize,
}

#[derive(Serialize, Deserialize)]
struct Record {
    id: RedemptionId,
    #[serde(flatten)]
    delivered: Delivered,
}

/// Operator-stated J/TH per worker, and the energy delivered per
/// redemption. Shared by the router (which records shares) and the
/// mine's HTTP routes (which read it).
#[derive(Debug, Default)]
pub struct RigEfficiency {
    stated: Mutex<BTreeMap<String, f64>>,
    /// What rigs state for themselves (`jth=` / `w=`), by worker. Not
    /// saved: a rig states it again each time it authorizes.
    reported: Mutex<BTreeMap<String, Stated>>,
    delivered: Mutex<HashMap<RedemptionId, Delivered>>,
    journal: OnceLock<Journal>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Check a worker name and efficiency the operator states.
pub fn validate(worker: &str, j_per_th: f64) -> Result<(), String> {
    validate_worker(worker)?;
    if !j_per_th.is_finite() || !J_PER_TH_RANGE.contains(&j_per_th) {
        return Err(format!(
            "efficiency for {worker} must be {} to {} J/TH",
            J_PER_TH_RANGE.start(),
            J_PER_TH_RANGE.end()
        ));
    }
    Ok(())
}

fn validate_worker(worker: &str) -> Result<(), String> {
    if worker.is_empty() || worker.trim() != worker {
        return Err("worker name must be non-empty with no surrounding spaces".into());
    }
    if worker.chars().count() > MAX_WORKER_LEN {
        return Err(format!(
            "worker name longer than {MAX_WORKER_LEN} characters"
        ));
    }
    if worker.chars().any(char::is_control) {
        return Err("worker name has control characters".into());
    }
    Ok(())
}

impl RigEfficiency {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load per-redemption totals journaled at `path` and keep journaling
    /// there. Only the first call takes effect.
    pub fn persist_to(&self, path: &Path) -> io::Result<()> {
        let (journal, records, skipped) = Journal::open::<Record>(path)?;
        if skipped > 0 {
            tracing::warn!(path = %path.display(), skipped, "skipped unreadable rig efficiency records");
        }
        let mut delivered = lock(&self.delivered);
        // Records are cumulative: the last one per redemption wins.
        for r in records {
            delivered.insert(r.id, r.delivered);
        }
        let mut compact: Vec<Record> = delivered
            .iter()
            .map(|(id, d)| Record {
                id: *id,
                delivered: *d,
            })
            .collect();
        compact.sort_by_key(|r| r.id.to_string());
        journal.rewrite(&compact)?;
        let _ = self.journal.set(journal);
        Ok(())
    }

    /// The J/TH used for `worker`: the operator's figure, else what the
    /// rig states as `jth=`, else none (a `w=` figure needs a rate: see
    /// [`Self::j_per_th_at`]).
    pub fn get(&self, worker: &str) -> Option<f64> {
        self.j_per_th_at(worker, None)
    }

    /// The J/TH used for `worker` measured at `rate_hs`: the operator's
    /// figure, else what the rig states (`w=` divided by the rate).
    pub fn j_per_th_at(&self, worker: &str, rate_hs: Option<f64>) -> Option<f64> {
        let stated = lock(&self.stated).get(worker).copied();
        stated.or_else(|| lock(&self.reported).get(worker)?.j_per_th(rate_hs))
    }

    /// Every efficiency the operator stated, by worker name.
    pub fn stated(&self) -> BTreeMap<String, f64> {
        lock(&self.stated).clone()
    }

    /// Everything rigs state for themselves, by worker.
    pub fn reported(&self) -> BTreeMap<String, Stated> {
        lock(&self.reported).clone()
    }

    /// Record what `worker`'s rig states for itself as it authorizes
    /// (its `jth=` or `w=` option), `None` if it gave none (the latest
    /// authorize under a worker name wins). Out-of-range values and bad
    /// names are ignored, as are new workers past [`MAX_RIGS`].
    pub fn report(&self, worker: &str, stated: Option<Stated>) {
        let mut reported = lock(&self.reported);
        match stated {
            None => {
                reported.remove(worker);
            }
            Some(s) => {
                if !s.valid()
                    || validate_worker(worker).is_err()
                    || (!reported.contains_key(worker) && reported.len() >= MAX_RIGS)
                {
                    return;
                }
                reported.insert(worker.to_string(), s);
            }
        }
    }

    /// State `worker`'s efficiency, or with `None` stop stating one.
    pub fn set(&self, worker: &str, j_per_th: Option<f64>) -> Result<(), String> {
        let mut stated = lock(&self.stated);
        match j_per_th {
            None => {
                validate_worker(worker)?;
                stated.remove(worker);
            }
            Some(j) => {
                validate(worker, j)?;
                if !stated.contains_key(worker) && stated.len() >= MAX_RIGS {
                    return Err(format!("at most {MAX_RIGS} rigs can have an efficiency"));
                }
                stated.insert(worker.to_string(), j);
            }
        }
        Ok(())
    }

    /// Apply several changes at once: all of them, or none if one is bad.
    pub fn set_many(&self, changes: &[(String, Option<f64>)]) -> Result<(), String> {
        let mut next = self.stated();
        for (w, j) in changes {
            match j {
                None => {
                    validate_worker(w)?;
                    next.remove(w);
                }
                Some(j) => {
                    validate(w, *j)?;
                    next.insert(w.clone(), *j);
                }
            }
        }
        if next.len() > MAX_RIGS {
            return Err(format!("at most {MAX_RIGS} rigs can have an efficiency"));
        }
        *lock(&self.stated) = next;
        Ok(())
    }

    /// Credit `hashes` from `rig` to redemption `id` at the rig's stated
    /// efficiency now (or as unstated work). `rate_hs` is the rig's
    /// measured rate, for a rig stating watts.
    pub fn record(&self, id: RedemptionId, rig: &str, hashes: f64, rate_hs: Option<f64>) {
        if !hashes.is_finite() || hashes <= 0.0 {
            return;
        }
        let j = self.j_per_th_at(rig, rate_hs);
        let mut delivered = lock(&self.delivered);
        let d = delivered.entry(id).or_default();
        match j {
            Some(j) => {
                d.stated_hashes += hashes;
                d.joules += hashes / HASHES_PER_TH * j;
            }
            None => d.unstated_hashes += hashes,
        }
        if let Some(journal) = self.journal.get() {
            let rec = Record { id, delivered: *d };
            if let Err(e) = journal.append(&rec) {
                tracing::warn!(redemption = %id, "rig efficiency journal write failed: {e}");
            }
        }
    }

    /// Energy behind redemption `id`'s credited work so far, if any share
    /// was recorded for it.
    pub fn delivered(&self, id: &RedemptionId) -> Option<Delivered> {
        lock(&self.delivered).get(id).copied()
    }

    /// The efficiency of `rigs` (`(worker, measured hashes/s)`) right now:
    /// their hashrate-weighted J/TH, null unless every one has a stated
    /// efficiency.
    pub fn current(&self, rigs: &[(String, f64)]) -> Current {
        let mut c = Current::default();
        let mut watts = 0.0;
        for (w, hs) in rigs {
            if !hs.is_finite() || *hs <= 0.0 {
                continue;
            }
            c.rigs += 1;
            c.hashrate_hs += hs;
            if let Some(j) = self.j_per_th_at(w, Some(*hs)) {
                c.rigs_stated += 1;
                watts += hs / HASHES_PER_TH * j;
            }
        }
        if c.rigs > 0 && c.rigs_stated == c.rigs {
            c.j_per_th = Some(watts / (c.hashrate_hs / HASHES_PER_TH));
            c.watts = Some(watts);
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rid(n: u8) -> RedemptionId {
        RedemptionId::from_bytes([n; 16])
    }

    #[test]
    fn unstated_rigs_have_no_efficiency() {
        let e = RigEfficiency::new();
        assert_eq!(e.get("a.rig"), None);
        e.set("a.rig", Some(20.0)).unwrap();
        assert_eq!(e.get("a.rig"), Some(20.0));
        assert_eq!(e.stated().len(), 1);
        e.set("a.rig", None).unwrap();
        assert_eq!(e.get("a.rig"), None);
    }

    #[test]
    fn bad_statements_are_refused() {
        let e = RigEfficiency::new();
        assert!(e.set("a", Some(0.0)).is_err());
        assert!(e.set("a", Some(-5.0)).is_err());
        assert!(e.set("a", Some(f64::NAN)).is_err());
        assert!(e.set("a", Some(5000.0)).is_err());
        assert!(e.set("", Some(20.0)).is_err());
        assert!(e.set(" a", Some(20.0)).is_err());
        assert!(e.set("a\nb", Some(20.0)).is_err());
        assert!(e.set(&"x".repeat(MAX_WORKER_LEN + 1), Some(20.0)).is_err());
        assert!(e.set("", None).is_err());
        assert!(e.stated().is_empty());
    }

    #[test]
    fn the_map_is_capped() {
        let e = RigEfficiency::new();
        let all: Vec<_> = (0..MAX_RIGS)
            .map(|i| (format!("r{i}"), Some(20.0)))
            .collect();
        e.set_many(&all).unwrap();
        assert!(e.set("one.more", Some(20.0)).is_err());
        // Changing one already stated still works.
        e.set("r0", Some(21.0)).unwrap();
        assert!(e.set_many(&[("one.more".into(), Some(20.0))]).is_err());
    }

    #[test]
    fn set_many_is_all_or_nothing() {
        let e = RigEfficiency::new();
        e.set("a", Some(20.0)).unwrap();
        let bad = [("b".to_string(), Some(15.0)), ("c".to_string(), Some(0.0))];
        assert!(e.set_many(&bad).is_err());
        assert_eq!(e.stated().len(), 1);
        e.set_many(&[("a".into(), None), ("b".into(), Some(15.0))])
            .unwrap();
        assert_eq!(
            e.stated().into_iter().collect::<Vec<_>>(),
            [("b".into(), 15.0)]
        );
        assert!(e.set_many(&[(String::new(), None)]).is_err());
    }

    #[test]
    fn current_is_hashrate_weighted_and_null_with_any_unstated_rig() {
        let e = RigEfficiency::new();
        // Nothing measured: nothing to report.
        assert_eq!(e.current(&[]).j_per_th, None);
        e.set("big", Some(20.0)).unwrap();
        e.set("small", Some(15.0)).unwrap();
        let rigs = vec![
            ("big".to_string(), 3e12),
            ("small".to_string(), 1e12),
            ("idle".to_string(), 0.0),
        ];
        let c = e.current(&rigs);
        // 3 TH/s × 20 + 1 TH/s × 15 = 75 W over 4 TH/s.
        assert_eq!(c.watts, Some(75.0));
        assert_eq!(c.j_per_th, Some(18.75));
        assert_eq!((c.rigs, c.rigs_stated), (2, 2));
        assert_eq!(c.hashrate_hs, 4e12);

        let mut with_unknown = rigs.clone();
        with_unknown.push(("mystery".into(), 1e12));
        let c = e.current(&with_unknown);
        assert_eq!(c.j_per_th, None);
        assert_eq!(c.watts, None);
        assert_eq!((c.rigs, c.rigs_stated), (3, 2));
    }

    #[test]
    fn delivered_uses_the_efficiency_at_share_time() {
        let e = RigEfficiency::new();
        e.set("a", Some(20.0)).unwrap();
        e.record(rid(1), "a", 1e12, None);
        e.set("a", Some(10.0)).unwrap();
        e.record(rid(1), "a", 1e12, None);
        let d = e.delivered(&rid(1)).unwrap();
        assert_eq!(d.joules(), Some(30.0));
        assert_eq!(d.j_per_th(), Some(15.0));
        // Junk is ignored.
        e.record(rid(1), "a", f64::NAN, None);
        e.record(rid(1), "a", 0.0, None);
        assert_eq!(e.delivered(&rid(1)), Some(d));
        assert_eq!(e.delivered(&rid(2)), None);
    }

    #[test]
    fn any_unstated_share_makes_delivered_null() {
        let e = RigEfficiency::new();
        e.set("a", Some(20.0)).unwrap();
        e.record(rid(1), "a", 1e12, None);
        e.record(rid(1), "conn-7", 1e9, None);
        let d = e.delivered(&rid(1)).unwrap();
        assert!(!d.complete());
        assert_eq!(d.j_per_th(), None);
        assert_eq!(d.joules(), None);
        assert_eq!(d.unstated_hashes, 1e9);
        assert_eq!(Delivered::default().j_per_th(), None);
    }

    #[test]
    fn delivered_totals_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rig-efficiency.jsonl");
        {
            let e = RigEfficiency::new();
            e.persist_to(&path).unwrap();
            e.set("a", Some(20.0)).unwrap();
            e.record(rid(1), "a", 1e12, None);
            e.record(rid(1), "a", 1e12, None);
            e.record(rid(2), "b", 5.0, None);
        }
        // A torn last line is skipped.
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"id\":");
        std::fs::write(&path, text).unwrap();

        let e = RigEfficiency::new();
        e.persist_to(&path).unwrap();
        assert_eq!(e.delivered(&rid(1)).unwrap().joules(), Some(40.0));
        assert_eq!(e.delivered(&rid(2)).unwrap().unstated_hashes, 5.0);
        // Compacted to one line per redemption.
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);
    }

    #[test]
    fn persist_to_reports_an_unreadable_path() {
        let dir = tempfile::tempdir().unwrap();
        let e = RigEfficiency::new();
        // A directory where the file should be.
        assert!(e.persist_to(dir.path()).is_err());
    }

    #[test]
    fn rig_stated_efficiency_fills_in_and_the_operator_wins() {
        let e = RigEfficiency::new();
        e.report("hashu.bitaxe", Some(Stated::JPerTh(17.5)));
        assert_eq!(e.get("hashu.bitaxe"), Some(17.5));
        assert!(e.stated().is_empty(), "not the operator's statement");
        assert_eq!(
            e.reported().get("hashu.bitaxe"),
            Some(&Stated::JPerTh(17.5))
        );
        let c = e.current(&[("hashu.bitaxe".into(), 1e12)]);
        assert_eq!(c.j_per_th, Some(17.5));

        e.set("hashu.bitaxe", Some(20.0)).unwrap();
        assert_eq!(e.get("hashu.bitaxe"), Some(20.0));
        e.record(rid(7), "hashu.bitaxe", 1e12, None);
        assert_eq!(e.delivered(&rid(7)).unwrap().joules, 20.0);
        e.set("hashu.bitaxe", None).unwrap();
        assert_eq!(e.get("hashu.bitaxe"), Some(17.5));

        // Bad values are ignored; an authorize without one clears it.
        e.report("hashu.bitaxe", Some(Stated::JPerTh(0.0)));
        e.report("hashu.bitaxe", Some(Stated::Watts(0.0)));
        e.report(" bad", Some(Stated::JPerTh(17.0)));
        assert_eq!(e.get("hashu.bitaxe"), Some(17.5));
        assert_eq!(e.get(" bad"), None);
        e.report("hashu.bitaxe", None);
        assert_eq!(e.get("hashu.bitaxe"), None);
    }

    #[test]
    fn rig_stated_efficiencies_are_capped() {
        let e = RigEfficiency::new();
        for i in 0..MAX_RIGS {
            e.report(&format!("w{i}"), Some(Stated::JPerTh(20.0)));
        }
        e.report("one-more", Some(Stated::JPerTh(20.0)));
        assert_eq!(e.get("one-more"), None);
        e.report("w0", Some(Stated::JPerTh(30.0)));
        assert_eq!(e.get("w0"), Some(30.0));
    }

    #[test]
    fn rigs_stating_watts_get_jth_from_their_rate() {
        let e = RigEfficiency::new();
        e.report("hashu.s19", Some(Stated::Watts(3250.0)));
        // No rate: no figure; at 100 TH/s, 32.5 J/TH.
        assert_eq!(e.get("hashu.s19"), None);
        assert_eq!(e.j_per_th_at("hashu.s19", Some(100e12)), Some(32.5));
        assert_eq!(e.j_per_th_at("hashu.s19", Some(0.0)), None);
        let c = e.current(&[("hashu.s19".into(), 100e12)]);
        assert_eq!(c.j_per_th, Some(32.5));
        assert_eq!(c.watts, Some(3250.0));
        e.record(rid(9), "hashu.s19", 1e12, Some(100e12));
        assert_eq!(e.delivered(&rid(9)).unwrap().j_per_th(), Some(32.5));
        e.record(rid(8), "hashu.s19", 1e12, None);
        assert_eq!(e.delivered(&rid(8)).unwrap().j_per_th(), None);
        // The operator's figure still wins.
        e.set("hashu.s19", Some(30.0)).unwrap();
        assert_eq!(e.j_per_th_at("hashu.s19", Some(100e12)), Some(30.0));
        assert!(!Stated::Watts(2e7).valid());
    }
}
