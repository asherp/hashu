//! Shared mine offers: each miner's ask, and how much they may sell.
//!
//! In a shared mine many small miners sell through one mine and are paid
//! per hash delivered. Each miner offers TiH at their own ask
//! (`ask_sats_per_eih`, like a supplier mine's), optionally up to an
//! amount they choose (`max_tih`).
//!
//! What a miner may sell is capped by the horizon rule the mine's own
//! stock follows ([`crate::stock`]): their average hashrate (EWMA,
//! half-life horizon / 2) × the horizon, minus what they sold and have not
//! delivered yet. Each delivery frees room to sell more.
//!
//! [`walk`] fills an amount from the cheapest ask up, as a
//! market order on an order book does (ties: the offer set first), and
//! prices it at each fill's ask. The buyer sees one total; the miners'
//! asks stay inside the mine.
//!
//! This module is the arithmetic only. The shared mine keeps offers and
//! each miner's average in the ops database (Postgres), next to the
//! dashboard's tables (`hashu-cli` `shared_mine`).

use hashu_core::denom::{msat_for_tih_at_sats_per_eih, tih_from_ths_hours};
use serde::Serialize;

use crate::stock::{half_life_hours, Ewma};

/// Longest miner name kept (registry names are at most 32 characters).
pub const MAX_MINER_LEN: usize = 64;

/// One miner's offer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Offer {
    pub miner: String,
    /// Whole sats per EiH (2^60 hashes).
    pub ask_sats_per_eih: u64,
    /// The most TiH the miner wants to sell; `None`: as much as the cap
    /// allows.
    pub max_tih: Option<u64>,
    /// When the offer was set, ms since the Unix epoch.
    pub set_ms: u64,
}

/// An offer with what it can sell now.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OfferView {
    #[serde(flatten)]
    pub offer: Offer,
    /// The miner's average hashrate, TH/s.
    pub average_ths: f64,
    /// Average × horizon, in TiH, before owed hashes come off.
    pub cap_tih: u64,
    /// Sold and not yet delivered.
    pub owed_tih: u64,
    /// What it can sell now: `min(max_tih, cap − owed)`.
    pub available_tih: u64,
}

/// Part of an amount filled from one offer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Fill {
    pub miner: String,
    pub tih: u64,
    pub ask_sats_per_eih: u64,
    /// `tih` at the ask, rounded up to the millisat.
    pub msat: u64,
}

/// What [`walk`] found for an amount.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Walk {
    pub amount_tih: u64,
    pub fills: Vec<Fill>,
    /// Sum of the fills: what the miners get.
    pub msat: u64,
}

/// Why an offer was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OfferError {
    #[error("ask must be at least 1 sat per EiH")]
    ZeroAsk,
    #[error("max_tih must be at least 1 TiH when given")]
    ZeroMax,
    #[error("miner name must be 1 to {MAX_MINER_LEN} characters")]
    BadMiner,
}

/// Check an offer before it is saved.
pub fn validate(
    miner: &str,
    ask_sats_per_eih: u64,
    max_tih: Option<u64>,
) -> Result<(), OfferError> {
    if miner.is_empty() || miner.chars().count() > MAX_MINER_LEN {
        return Err(OfferError::BadMiner);
    }
    if ask_sats_per_eih == 0 {
        return Err(OfferError::ZeroAsk);
    }
    if max_tih == Some(0) {
        return Err(OfferError::ZeroMax);
    }
    Ok(())
}

/// Fold a sample `ths` at `now_ms` into a miner's average, for a horizon
/// of `horizon_hours`.
pub fn observe(avg: &mut Ewma, ths: f64, horizon_hours: f64, now_ms: u64) {
    avg.observe(ths, half_life_hours(horizon_hours), now_ms);
}

/// What `offer` can sell now, for a miner averaging `average_ths` that
/// owes `owed_tih`.
pub fn view(offer: Offer, average_ths: f64, horizon_hours: f64, owed_tih: u64) -> OfferView {
    let cap = tih_from_ths_hours(average_ths, horizon_hours.max(0.0));
    let cap_tih = if cap.is_finite() && cap > 0.0 {
        cap.floor().min(u64::MAX as f64) as u64
    } else {
        0
    };
    let room = cap_tih.saturating_sub(owed_tih);
    let available_tih = offer.max_tih.map_or(room, |m| m.min(room));
    OfferView {
        offer,
        average_ths,
        cap_tih,
        owed_tih,
        available_tih,
    }
}

/// Sort offers cheapest first; ties go to the offer set first.
pub fn sort(views: &mut [OfferView]) {
    views.sort_by(|a, b| {
        (a.offer.ask_sats_per_eih, a.offer.set_ms, &a.offer.miner).cmp(&(
            b.offer.ask_sats_per_eih,
            b.offer.set_ms,
            &b.offer.miner,
        ))
    });
}

/// Fill `amount_tih` from the cheapest ask up. `None` when the offers
/// can't cover it (or a price overflows).
pub fn walk(views: &[OfferView], amount_tih: u64) -> Option<Walk> {
    let mut sorted: Vec<OfferView> = views
        .iter()
        .filter(|v| v.available_tih > 0)
        .cloned()
        .collect();
    sort(&mut sorted);
    let mut left = amount_tih;
    let mut fills = Vec::new();
    let mut msat: u64 = 0;
    for v in sorted {
        if left == 0 {
            break;
        }
        let tih = left.min(v.available_tih);
        let m = msat_for_tih_at_sats_per_eih(tih, v.offer.ask_sats_per_eih)?;
        msat = msat.checked_add(m)?;
        fills.push(Fill {
            miner: v.offer.miner,
            tih,
            ask_sats_per_eih: v.offer.ask_sats_per_eih,
            msat: m,
        });
        left -= tih;
    }
    (left == 0 && amount_tih > 0).then_some(Walk {
        amount_tih,
        fills,
        msat,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashu_core::denom::TIH_PER_EIH;

    const HOUR_MS: u64 = 3_600_000;

    fn offer(m: &str, ask: u64, max: Option<u64>, set_ms: u64) -> Offer {
        Offer {
            miner: m.into(),
            ask_sats_per_eih: ask,
            max_tih: max,
            set_ms,
        }
    }

    #[test]
    fn bad_offers_are_refused() {
        assert_eq!(validate("a", 0, None), Err(OfferError::ZeroAsk));
        assert_eq!(validate("a", 1, Some(0)), Err(OfferError::ZeroMax));
        assert_eq!(validate("", 1, None), Err(OfferError::BadMiner));
        let long = "x".repeat(MAX_MINER_LEN + 1);
        assert_eq!(validate(&long, 1, None), Err(OfferError::BadMiner));
        assert_eq!(validate("a", 1, Some(1)), Ok(()));
    }

    #[test]
    fn cap_is_average_hashrate_times_horizon_minus_owed() {
        // No hashrate: nothing to sell.
        assert_eq!(
            view(offer("a", 600, None, 1), 0.0, 24.0, 0).available_tih,
            0
        );
        let cap = tih_from_ths_hours(1.0, 24.0).floor() as u64;
        let v = view(offer("a", 600, None, 1), 1.0, 24.0, 1_000);
        assert_eq!(v.cap_tih, cap);
        assert_eq!(v.owed_tih, 1_000);
        assert_eq!(v.available_tih, cap - 1_000);
        // A miner may cap himself.
        assert_eq!(
            view(offer("b", 600, Some(100), 1), 1.0, 24.0, 0).available_tih,
            100
        );
        // Owing more than the cap leaves nothing, never less.
        assert_eq!(
            view(offer("a", 600, None, 1), 1.0, 24.0, u64::MAX).available_tih,
            0
        );
        // A bad horizon sells nothing.
        assert_eq!(view(offer("a", 600, None, 1), 1.0, f64::NAN, 0).cap_tih, 0);
    }

    #[test]
    fn a_miner_whose_rigs_leave_stops_selling_as_the_average_falls() {
        let mut avg = Ewma::default();
        observe(&mut avg, 2.0, 2.0, 0);
        // One half-life (horizon / 2 = 1 h) with no rigs halves it.
        observe(&mut avg, 0.0, 2.0, HOUR_MS);
        assert!((avg.ths() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn walk_fills_from_the_cheapest_ask_up() {
        let v = |m: &str, ask, avail, set_ms| OfferView {
            offer: offer(m, ask, None, set_ms),
            average_ths: 0.0,
            cap_tih: avail,
            owed_tih: 0,
            available_tih: avail,
        };
        let eih = TIH_PER_EIH;
        let views = vec![
            v("dear", 700, eih, 1),
            v("tied", 500, eih, 3),
            v("cheap", 500, eih / 2, 2),
            v("empty", 100, 0, 0),
        ];
        let w = walk(&views, eih).unwrap();
        let got: Vec<_> = w.fills.iter().map(|f| (f.miner.as_str(), f.tih)).collect();
        // Cheapest first; ties go to the offer set first.
        assert_eq!(got, [("cheap", eih / 2), ("tied", eih / 2)]);
        assert_eq!(w.msat, 500_000);
        // Past the cheap ones it walks up to the dear one.
        let w = walk(&views, 2 * eih).unwrap();
        assert_eq!(w.fills.len(), 3);
        assert_eq!(w.msat, 500_000 + 250_000 + 350_000);
        // More than everyone has, or nothing at all: no fill.
        assert_eq!(walk(&views, 3 * eih), None);
        assert_eq!(walk(&views, 0), None);
        assert_eq!(walk(&[], 1), None);
        // A price that overflows is no fill.
        assert_eq!(walk(&[v("big", u64::MAX, u64::MAX, 0)], u64::MAX), None);
    }
}
