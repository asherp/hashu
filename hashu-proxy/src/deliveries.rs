//! Hashes each miner delivered to each redemption.
//!
//! A shared mine pays each miner for the hashes their rigs delivered
//! (pay per hash), so it needs to know, per miner, how much of each
//! redemption they filled. [`MinerDeliveries`] keeps that count.
//!
//! A miner is the supplier key the router gives a rig (its authorize user
//! up to the first `.`, or a registered supplier's name; see
//! [`crate::home::MinerIdentity::supplier`]). Only shares the ledger
//! credited count: a share that lands after its redemption finished
//! counts for nobody, so a miner's total for a redemption never exceeds
//! what the redeemer was charged for (overshoot on the last share
//! included, as the ledger counts it).
//!
//! Journaled one cumulative line per share, compacted on open, so the
//! counts survive a restart alongside the ledger.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use hashu_core::journal::Journal;
use hashu_core::redemption::RedemptionId;
use serde::{Deserialize, Serialize};

/// Longest miner key kept; longer keys are cut to this many characters.
pub const MAX_MINER_LEN: usize = 256;

#[derive(Serialize, Deserialize)]
struct Record {
    miner: String,
    id: RedemptionId,
    /// Decimal, like the ledger's credits (u128 doesn't fit JSON numbers).
    hashes: String,
}

/// One miner's delivered work.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct MinerTotal {
    pub miner: String,
    /// Hashes delivered to every redemption.
    pub hashes: u128,
    /// Hashes per redemption, by id.
    pub redemptions: BTreeMap<String, u128>,
}

/// Per miner, per redemption delivered hashes. Shared by the share
/// crediter (which records) and the operator API (which reads).
#[derive(Debug, Default)]
pub struct MinerDeliveries {
    by_miner: Mutex<HashMap<String, HashMap<RedemptionId, u128>>>,
    journal: OnceLock<Journal>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn key(miner: &str) -> String {
    miner.chars().take(MAX_MINER_LEN).collect()
}

impl MinerDeliveries {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load counts journaled at `path` and keep journaling there. Only the
    /// first call takes effect.
    pub fn persist_to(&self, path: &Path) -> io::Result<()> {
        let (journal, records, skipped) = Journal::open::<Record>(path)?;
        let mut bad = skipped;
        let mut by_miner = lock(&self.by_miner);
        // Records are cumulative: the last one per (miner, redemption) wins.
        for r in records {
            match r.hashes.parse::<u128>() {
                Ok(h) => {
                    by_miner.entry(r.miner).or_default().insert(r.id, h);
                }
                Err(_) => bad += 1,
            }
        }
        if bad > 0 {
            tracing::warn!(path = %path.display(), skipped = bad, "skipped unreadable miner delivery records");
        }
        let mut compact: Vec<Record> = by_miner
            .iter()
            .flat_map(|(m, ids)| {
                ids.iter().map(|(id, h)| Record {
                    miner: m.clone(),
                    id: *id,
                    hashes: h.to_string(),
                })
            })
            .collect();
        compact.sort_by(|a, b| {
            (a.miner.as_str(), a.id.to_string()).cmp(&(b.miner.as_str(), b.id.to_string()))
        });
        journal.rewrite(&compact)?;
        let _ = self.journal.set(journal);
        Ok(())
    }

    /// Count `hashes` that `miner` delivered to redemption `id`.
    pub fn record(&self, miner: &str, id: RedemptionId, hashes: u128) {
        if hashes == 0 || miner.is_empty() {
            return;
        }
        let miner = key(miner);
        let mut by_miner = lock(&self.by_miner);
        let total = by_miner
            .entry(miner.clone())
            .or_default()
            .entry(id)
            .or_default();
        *total = total.saturating_add(hashes);
        if let Some(journal) = self.journal.get() {
            let rec = Record {
                miner,
                id,
                hashes: total.to_string(),
            };
            if let Err(e) = journal.append(&rec) {
                tracing::warn!(redemption = %id, "miner delivery journal write failed: {e}");
            }
        }
    }

    /// Hashes `miner` delivered to `id`.
    pub fn delivered(&self, miner: &str, id: &RedemptionId) -> u128 {
        lock(&self.by_miner)
            .get(&key(miner))
            .and_then(|ids| ids.get(id))
            .copied()
            .unwrap_or(0)
    }

    /// Each miner who delivered to `id`, with their hashes, most first.
    pub fn for_redemption(&self, id: &RedemptionId) -> Vec<(String, u128)> {
        let mut v: Vec<(String, u128)> = lock(&self.by_miner)
            .iter()
            .filter_map(|(m, ids)| ids.get(id).map(|h| (m.clone(), *h)))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    }

    /// Every miner's delivered work, most first.
    pub fn totals(&self) -> Vec<MinerTotal> {
        let mut v: Vec<MinerTotal> = lock(&self.by_miner)
            .iter()
            .map(|(m, ids)| MinerTotal {
                miner: m.clone(),
                hashes: ids.values().fold(0u128, |a, h| a.saturating_add(*h)),
                redemptions: ids.iter().map(|(id, h)| (id.to_string(), *h)).collect(),
            })
            .collect();
        v.sort_by(|a, b| b.hashes.cmp(&a.hashes).then(a.miner.cmp(&b.miner)));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rid(n: u8) -> RedemptionId {
        RedemptionId::from_bytes([n; 16])
    }

    #[test]
    fn counts_per_miner_and_redemption() {
        let d = MinerDeliveries::new();
        d.record("alice", rid(1), 10);
        d.record("alice", rid(1), 5);
        d.record("alice", rid(2), 1);
        d.record("bob", rid(1), 20);
        // Nothing, or nobody, counts for nothing.
        d.record("bob", rid(2), 0);
        d.record("", rid(2), 7);

        assert_eq!(d.delivered("alice", &rid(1)), 15);
        assert_eq!(d.delivered("bob", &rid(2)), 0);
        assert_eq!(d.delivered("carol", &rid(1)), 0);
        assert_eq!(
            d.for_redemption(&rid(1)),
            [("bob".to_string(), 20), ("alice".to_string(), 15)]
        );
        assert!(d.for_redemption(&rid(3)).is_empty());

        let t = d.totals();
        assert_eq!(t.len(), 2);
        assert_eq!((t[0].miner.as_str(), t[0].hashes), ("bob", 20));
        assert_eq!((t[1].miner.as_str(), t[1].hashes), ("alice", 16));
        assert_eq!(t[1].redemptions[&rid(2).to_string()], 1);
    }

    #[test]
    fn ties_sort_by_name_and_long_names_are_cut() {
        let d = MinerDeliveries::new();
        d.record("b", rid(1), 3);
        d.record("a", rid(1), 3);
        let long = "x".repeat(MAX_MINER_LEN + 10);
        d.record(&long, rid(1), 1);
        let names: Vec<_> = d.totals().into_iter().map(|t| t.miner).collect();
        assert_eq!(names[..2], ["a".to_string(), "b".to_string()]);
        assert_eq!(names[2].chars().count(), MAX_MINER_LEN);
        assert_eq!(d.delivered(&long, &rid(1)), 1);
    }

    #[test]
    fn huge_counts_saturate() {
        let d = MinerDeliveries::new();
        d.record("a", rid(1), u128::MAX);
        d.record("a", rid(1), 1);
        d.record("a", rid(2), 1);
        assert_eq!(d.delivered("a", &rid(1)), u128::MAX);
        assert_eq!(d.totals()[0].hashes, u128::MAX);
    }

    #[test]
    fn counts_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("miner-deliveries.jsonl");
        {
            let d = MinerDeliveries::new();
            d.persist_to(&path).unwrap();
            d.record("alice", rid(1), 10);
            d.record("alice", rid(1), 10);
            d.record("bob", rid(2), u128::MAX - 1);
        }
        // A torn last line and a bad count are skipped.
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(&format!(
            "{{\"miner\":\"carol\",\"id\":\"{}\",\"hashes\":\"lots\"}}\n{{\"miner\":",
            rid(3)
        ));
        std::fs::write(&path, text).unwrap();

        let d = MinerDeliveries::new();
        d.persist_to(&path).unwrap();
        assert_eq!(d.delivered("alice", &rid(1)), 20);
        assert_eq!(d.delivered("bob", &rid(2)), u128::MAX - 1);
        assert_eq!(d.delivered("carol", &rid(3)), 0);
        // Compacted to one line per miner and redemption.
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);
        // And keeps journaling.
        d.record("alice", rid(1), 1);
        let d2 = MinerDeliveries::new();
        d2.persist_to(&path).unwrap();
        assert_eq!(d2.delivered("alice", &rid(1)), 21);
    }

    #[test]
    fn persist_to_reports_an_unreadable_path() {
        let dir = tempfile::tempdir().unwrap();
        assert!(MinerDeliveries::new().persist_to(dir.path()).is_err());
    }
}
