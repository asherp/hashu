//! The ehash reserve: a mine solvent in hashes (#257).
//!
//! Everything a mine owes in TiH must be either deliverable by its rigs
//! or already held as work:
//!
//! ```text
//! owed TiH <= planned supply TiH + TiH covered by held reserve ehash
//! ```
//!
//! - **Owed** is what the epoch planner sells against: vouchers in
//!   holders' hands (current, perpetual and unsealed expired ones),
//!   paid-but-unminted quotes, the undelivered rest of open redemptions,
//!   TiH dated to future epochs, and sealed epochs still waiting their
//!   turn to be mined into the pool.
//! - **Planned supply** is the operator's plan, a forecast: the planner's
//!   capacity per epoch over the horizon (the measured average and
//!   rentals for the current epoch, the hashrate plan or the average
//!   carried forward for later ones). Capacity an epoch doesn't use is
//!   lost: an epoch's rigs can't deliver what is only owed later, so the
//!   shortfall is what overflows the last epoch in view ([`coverage`]),
//!   plus TiH dated beyond it.
//! - **Reserve** is ehash the mine holds for holders at its reserve pools
//!   (the expired-epoch pool and its backups), counted as work at each
//!   pool day's share scale ([`crate::hashpool::tih_per_ehash`]). A day
//!   the pool hasn't paid out yet counts at [`UNPAID_WEIGHT`].
//! - **Gap** = shortfall − reserve. While it is above zero the mine sells
//!   nothing new and mines owed hashes into the reserve instead.

use std::collections::BTreeMap;

use cdk::nuts::Proofs;
use hashu_core::epoch::PlanRow;
use serde::Serialize;

/// What one ehash of a day the pool hasn't paid out yet counts for, as a
/// share of its work: the pool may still pay less for it, or nothing.
pub const UNPAID_WEIGHT: f64 = 0.5;

/// Gaps under one TiH are rounding, not a shortfall.
pub const MIN_GAP_TIH: f64 = 1.0;

/// Ehash the reserve holds in one pool unit.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Holding {
    /// The pool mint it is held at.
    pub mint: String,
    pub unit: String,
    pub ehash: u64,
    /// TiH one ehash stands for at the pool's share scale; `None` when the
    /// pool doesn't say (it then counts for nothing).
    pub tih_per_ehash: Option<u64>,
    /// The pool's stage for the day (`mining`, `waiting`, `paid`), if it
    /// answered.
    pub stage: Option<String>,
}

impl Holding {
    /// The work it stands for.
    pub fn full_tih(&self) -> f64 {
        self.tih_per_ehash
            .map_or(0.0, |r| r.saturating_mul(self.ehash) as f64)
    }

    /// What it counts for toward coverage.
    pub fn counted_tih(&self) -> f64 {
        let w = if self.stage.as_deref() == Some("paid") {
            1.0
        } else {
            UNPAID_WEIGHT
        };
        self.full_tih() * w
    }
}

/// The invariant's terms, all in TiH.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Coverage {
    /// Everything owed.
    pub owed_tih: f64,
    /// The operator's planned supply over the horizon (a forecast).
    pub planned_supply_tih: f64,
    /// Of what is owed, what the planned supply can deliver in time.
    pub deliverable_tih: f64,
    /// Owed beyond what the planned supply delivers.
    pub shortfall_tih: f64,
    /// Work the reserve's ehash stands for.
    pub reserve_full_tih: f64,
    /// What the reserve counts for (unpaid days discounted).
    pub reserve_tih: f64,
    /// `shortfall − reserve`, never below zero.
    pub gap_tih: f64,
    /// The invariant holds: no gap.
    pub solvent: bool,
}

/// The invariant's terms from the planner's `rows` (current epoch first),
/// TiH dated to epochs beyond them, and the reserve's `holdings`.
pub fn coverage(rows: &[PlanRow], dated_beyond: f64, holdings: &[Holding]) -> Coverage {
    let planned_supply_tih: f64 = rows.iter().map(|r| r.capacity_tih.max(0.0)).sum();
    // Owed: what the first row carries plus what each later row adds.
    let mut owed = rows.first().map_or(0.0, |r| r.owed_tih.max(0.0));
    let mut carry = 0.0;
    for (i, r) in rows.iter().enumerate() {
        if i > 0 {
            owed += (r.owed_tih - carry).max(0.0);
        }
        carry = (r.owed_tih - r.capacity_tih).max(0.0);
    }
    let beyond = dated_beyond.max(0.0);
    let owed_tih = owed + beyond;
    let shortfall_tih = carry + beyond;
    let reserve_full_tih: f64 = holdings.iter().map(Holding::full_tih).sum();
    let reserve_tih: f64 = holdings.iter().map(Holding::counted_tih).sum();
    let gap = (shortfall_tih - reserve_tih).max(0.0);
    let gap_tih = if gap < MIN_GAP_TIH { 0.0 } else { gap };
    Coverage {
        owed_tih,
        planned_supply_tih,
        deliverable_tih: (owed_tih - shortfall_tih).max(0.0),
        shortfall_tih,
        reserve_full_tih,
        reserve_tih,
        gap_tih,
        solvent: gap_tih == 0.0,
    }
}

/// Which of `units`' proofs to move into an expired epoch's pot owing
/// `need_tih`, valued at `rates` (TiH per ehash, by unit): the largest
/// proofs that still fit, oldest unit first, never past what is owed.
/// Units without a rate stay. What isn't covered is mined as usual.
pub fn pick(
    units: &BTreeMap<String, Proofs>,
    rates: &BTreeMap<String, u64>,
    need_tih: u64,
) -> (BTreeMap<String, Proofs>, u64) {
    let mut left = need_tih;
    let mut out: BTreeMap<String, Proofs> = BTreeMap::new();
    for (unit, proofs) in units {
        let Some(&rate) = rates.get(unit).filter(|r| **r > 0) else {
            continue;
        };
        let mut sorted = proofs.clone();
        sorted.sort_by_key(|p| std::cmp::Reverse(u64::from(p.amount)));
        for p in sorted {
            let worth = u64::from(p.amount).saturating_mul(rate);
            if worth <= left {
                left -= worth;
                out.entry(unit.clone()).or_default().push(p);
            }
        }
    }
    (out, need_tih - left)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdk::nuts::{Id, Proof, PublicKey, SecretKey};
    use std::str::FromStr;

    fn proof(amount: u64) -> Proof {
        let c: PublicKey = SecretKey::generate().public_key();
        Proof::new(
            amount.into(),
            Id::from_str("009a1f293253e41e").unwrap(),
            cdk::secret::Secret::generate(),
            c,
        )
    }

    fn row(epoch: u64, capacity: f64, owed: f64) -> PlanRow {
        PlanRow {
            epoch,
            hours_in_window: 1.0,
            capacity_tih: capacity,
            owed_tih: owed,
            free_tih: (capacity - owed).max(0.0),
        }
    }

    fn hold(ehash: u64, rate: Option<u64>, stage: Option<&str>) -> Holding {
        Holding {
            mint: "https://pool".into(),
            unit: "hash_a_1".into(),
            ehash,
            tih_per_ehash: rate,
            stage: stage.map(str::to_string),
        }
    }

    #[test]
    fn supply_covering_everything_is_solvent() {
        let c = coverage(&[row(10, 5_000.0, 3_000.0)], 0.0, &[]);
        assert_eq!(c.owed_tih, 3_000.0);
        assert_eq!(c.planned_supply_tih, 5_000.0);
        assert_eq!(c.deliverable_tih, 3_000.0);
        assert_eq!(c.shortfall_tih, 0.0);
        assert!(c.solvent);
    }

    #[test]
    fn overflow_past_the_last_epoch_is_the_shortfall() {
        // Epoch 10 owes 3,000 with 1,000 of supply: 2,000 carries into 11,
        // which adds 500 dated and has 1,500 of supply: 1,000 short. 200
        // more are dated beyond the window.
        let rows = [row(10, 1_000.0, 3_000.0), row(11, 1_500.0, 2_500.0)];
        let c = coverage(&rows, 200.0, &[]);
        assert_eq!(c.owed_tih, 3_700.0);
        assert_eq!(c.planned_supply_tih, 2_500.0);
        assert_eq!(c.shortfall_tih, 1_200.0);
        assert_eq!(c.deliverable_tih, 2_500.0);
        assert_eq!(c.gap_tih, 1_200.0);
        assert!(!c.solvent);
    }

    #[test]
    fn idle_capacity_does_not_cover_later_debts() {
        // Epoch 10 has 5,000 spare but epoch 11 owes 1,000 with none.
        let rows = [row(10, 5_000.0, 0.0), row(11, 0.0, 1_000.0)];
        let c = coverage(&rows, 0.0, &[]);
        assert_eq!(c.owed_tih, 1_000.0);
        assert_eq!(c.shortfall_tih, 1_000.0);
    }

    #[test]
    fn the_reserve_covers_the_gap_and_unpaid_days_count_less() {
        let rows = [row(10, 0.0, 1_000.0)];
        // 32 ehash at 32 TiH each = 1,024 TiH of work, paid: covered.
        let paid = coverage(&rows, 0.0, &[hold(32, Some(32), Some("paid"))]);
        assert_eq!(paid.reserve_full_tih, 1_024.0);
        assert!(paid.solvent);
        // The same work on a day still mining counts half.
        let unpaid = coverage(&rows, 0.0, &[hold(32, Some(32), Some("mining"))]);
        assert_eq!(unpaid.reserve_tih, 512.0);
        assert_eq!(unpaid.gap_tih, 488.0);
        // No share scale: it stands for nothing.
        let flat = coverage(&rows, 0.0, &[hold(32, None, Some("paid"))]);
        assert_eq!(flat.reserve_full_tih, 0.0);
        assert_eq!(flat.gap_tih, 1_000.0);
        // Under one TiH short is rounding.
        let close = coverage(&[row(10, 999.5, 1_000.0)], 0.0, &[]);
        assert!(close.solvent);
        assert!(coverage(&[], 0.0, &[]).solvent);
    }

    #[test]
    fn picks_the_largest_proofs_that_fit_what_is_owed() {
        let mut units = BTreeMap::new();
        units.insert(
            "a".to_string(),
            vec![proof(1), proof(8), proof(4), proof(2)],
        );
        units.insert("b".to_string(), vec![proof(16)]);
        units.insert("c".to_string(), vec![proof(4)]);
        let rates: BTreeMap<String, u64> = [("a".to_string(), 10), ("b".to_string(), 1)].into();
        // 135 TiH owed: a's 8 (80), 4 (40), 1 (10) fit; 2 (20) doesn't;
        // b's 16 doesn't fit the 5 left; c has no rate.
        let (picked, tih) = pick(&units, &rates, 135);
        let amounts: Vec<u64> = picked["a"].iter().map(|p| u64::from(p.amount)).collect();
        assert_eq!(amounts, vec![8, 4, 1]);
        assert!(!picked.contains_key("b"));
        assert!(!picked.contains_key("c"));
        assert_eq!(tih, 130);
        // Owing more than all of it takes everything that has a rate.
        let (all, tih) = pick(&units, &rates, 1_000);
        assert_eq!(all["a"].len(), 4);
        assert_eq!(all["b"].len(), 1);
        assert_eq!(tih, 150 + 16);
    }
}
