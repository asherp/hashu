//! Automatic MiningRigRentals renting: what the mine should rent.
//!
//! Proposes rentals so the mine always has a small base of hashrate and
//! clears waiting redemptions in time:
//!
//! - **Base lanes.** `lanes` staggered rentals of `lane_hours` each. Half
//!   the daily budget (`max_sats_per_day`) sets the base: the most TH/s
//!   whose rigs, at today's listing, cost no more than that a day; the
//!   other half is left for the backlog check. Base rigs are the best
//!   value on the listing, cheapest per delivered hash over the whole
//!   rental, as the price grid's cheapest cell ([`base_lanes`]); with own
//!   rigs or a base, small orders sell at hashprice. When a
//!   lane's rental is about to end, its next one starts. With nothing to
//!   redeem the base mines into the default pool.
//! - **Backlog check.** Every `check_every_hours`, and as soon as a
//!   redemption opens after the last one ([`State::new_order`]), it compares the hashrate
//!   needed to finish the waiting redeemed work within `finish_within_hours`
//!   with what is there, and rents the gap for that long, in doubling sizes
//!   over at most `max_extra_rigs` rigs, within what the budget has left.
//!   When its half can't cover the gap, the check says roughly what daily
//!   budget would; the mine never raises the budget itself.
//! - **Limits.** A price cap per TH/s per day, a cost cap per rental and a cost
//!   cap per rolling 24 h. A rental a limit stops is logged as stopped, with the
//!   limit that stopped it.
//!
//! Rigs are ranked by effective price: asking price over the share of the
//! advertised hashrate a rig is expected to deliver (its RPI score, or
//! `new_rig_delivery` for a rig with no score yet).
//!
//! Nothing here talks to MRR. [`step`] proposes; the caller rents a proposal
//! (after the operator confirms it, or by itself with [`Settings::auto`]) and
//! records it with [`State::rented`], so lanes renew and spend adds up.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// Hashes in one TiH.
const TIH: f64 = (1u64 << 40) as f64;
/// Hashes in one PiH.
const PIH: f64 = (1u64 << 50) as f64;
const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 24 * HOUR_MS;
/// A lane's next rental is planned this long before the running one ends.
pub const HANDOVER_MS: u64 = 10 * 60_000;
/// MRR's smallest charge for a rental: 0.000001 BTC.
pub const MIN_RENTAL_SATS: f64 = 100.0;
/// Log entries kept.
pub const LOG_KEEP: usize = 500;

/// A rental started this recently may not be mining yet, so the backlog
/// check counts it on top of the live hashrate.
pub const CONNECT_MS: u64 = 15 * 60_000;

/// The operator's settings. Every number is a setting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Rent proposals without asking. Off by default: each rental waits for
    /// the operator to confirm it.
    pub auto: bool,
    /// Base rigs; 0 = no base (the default: the whole budget is for
    /// redemptions). Sized from half of `max_sats_per_day`.
    pub lanes: u32,
    pub lane_hours: f64,
    pub check_every_hours: f64,
    pub finish_within_hours: f64,
    pub max_extra_rigs: u32,
    /// Highest asking price taken, sats per TH/s per day.
    pub max_sats_per_th_day: f64,
    pub max_sats_per_rental: u64,
    pub max_sats_per_day: u64,
    /// MRR's renter fee on top of the price, basis points.
    pub fee_bps: u32,
    /// Share of advertised hashrate assumed for a rig with no RPI score.
    pub new_rig_delivery: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto: false,
            lanes: 0,
            lane_hours: 6.0,
            check_every_hours: 3.0,
            finish_within_hours: 6.0,
            max_extra_rigs: 10,
            max_sats_per_th_day: 120.0,
            max_sats_per_rental: 3_000,
            max_sats_per_day: 15_000,
            fee_bps: 300,
            new_rig_delivery: 0.8,
        }
    }
}

impl Settings {
    /// `Err` names the first setting out of range.
    pub fn validate(&self) -> Result<(), String> {
        let hours = |name: &str, h: f64| {
            if h.is_finite() && h > 0.0 && h <= 24.0 {
                Ok(())
            } else {
                Err(format!("{name} must be over 0 and at most 24 hours"))
            }
        };
        if self.lanes > 10 {
            return Err("lanes must be 0 to 10".into());
        }
        hours("lane_hours", self.lane_hours)?;
        hours("check_every_hours", self.check_every_hours)?;
        hours("finish_within_hours", self.finish_within_hours)?;
        if self.finish_within_hours < min_finish_within_hours() - 1e-9 {
            return Err("finish_within_hours must be at least 1 minute".into());
        }
        if self.max_extra_rigs > 50 {
            return Err("max_extra_rigs must be at most 50".into());
        }
        if !(self.max_sats_per_th_day.is_finite() && self.max_sats_per_th_day > 0.0) {
            return Err("max_sats_per_th_day must be over 0".into());
        }
        if self.fee_bps > 10_000 {
            return Err("fee_bps must be at most 10000".into());
        }
        if !(self.new_rig_delivery > 0.0 && self.new_rig_delivery <= 1.0) {
            return Err("new_rig_delivery must be over 0 and at most 1".into());
        }
        Ok(())
    }

    /// Price with MRR's fee, sats per TH/s per day.
    fn with_fee(&self, sats_per_th_day: f64) -> f64 {
        sats_per_th_day * (1.0 + self.fee_bps as f64 / 10_000.0)
    }
}

/// One rig from MRR's public listing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListedRig {
    pub id: u64,
    pub ths: f64,
    pub sats_per_th_day: f64,
    pub min_hours: f64,
    pub max_hours: f64,
    /// MRR's reliability score, 0–100; `None` for a rig with no history.
    pub rpi: Option<f64>,
}

impl ListedRig {
    /// Share of advertised hashrate expected.
    pub fn delivery(&self, s: &Settings) -> f64 {
        match self.rpi {
            Some(r) if r.is_finite() => (r / 100.0).clamp(0.5, 1.0),
            _ => s.new_rig_delivery,
        }
    }

    /// Asking price per delivered TH/s per day.
    pub fn effective_price(&self, s: &Settings) -> f64 {
        self.sats_per_th_day / self.delivery(s)
    }

    /// Whole sats for `hours`, with the fee and MRR's minimum charge.
    pub fn cost_sats(&self, hours: f64, s: &Settings) -> u64 {
        let base = (self.ths * self.sats_per_th_day * hours / 24.0).max(MIN_RENTAL_SATS);
        (base * (1.0 + s.fee_bps as f64 / 10_000.0)).ceil() as u64
    }

    fn fits(&self, hours: f64) -> bool {
        self.min_hours <= hours + 1e-9 && hours <= self.max_hours + 1e-9
    }
}

/// msat per PiH of a rig's asking price with the fee, per delivered hash.
pub fn msat_per_pih(sats_per_th_day_with_fee: f64) -> f64 {
    // 1 TH/s for a day is 86,400e12 hashes.
    sats_per_th_day_with_fee * 1_000.0 / (86_400e12 / PIH)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Purpose {
    Lane { lane: u32 },
    Extra,
}

/// A proposed or made rental.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rental {
    #[serde(flatten)]
    pub purpose: Purpose,
    pub rig_id: u64,
    pub ths: f64,
    pub delivery: f64,
    pub hours: f64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub cost_sats: u64,
    pub sats_per_th_day: f64,
    /// Delivered cost with fee, msat per PiH.
    pub msat_per_pih: f64,
    /// Costs more per hash than the mine sells for.
    pub above_sale_price: bool,
    /// Rig part of the worker name, e.g. `mrr-accio-lumos`. Also names the
    /// proposal.
    pub worker: String,
    /// MRR's rental id, once rented.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mrr_id: Option<String>,
    /// The saved pool and pool profile made for it on MRR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
}

impl Rental {
    fn running(&self, now: u64) -> bool {
        self.start_ms <= now && now < self.end_ms
    }
}

/// Why a wanted rental was not proposed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Stop {
    /// No listed rig of a fitting size and length.
    NoRig,
    /// Every fitting rig asks more than the price cap.
    PriceCap { cheapest_sats_per_th_day: f64 },
    /// Every fitting rig under the price cap costs more than one rental may.
    RentalCap { cheapest_cost_sats: u64 },
    /// The rental would take the last 24 h over the daily cap.
    DailyCap { spent_sats: u64, cost_sats: u64 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    /// Waiting to be rented.
    Propose(Rental),
    /// A limit stopped it.
    Stopped {
        #[serde(flatten)]
        purpose: Purpose,
        wanted_ths: f64,
        #[serde(flatten)]
        stop: Stop,
    },
    /// Rented on MRR (log only).
    Rented(Rental),
    /// MRR refused it (log only).
    Failed {
        #[serde(flatten)]
        purpose: Purpose,
        worker: String,
        ths: f64,
        error: String,
    },
}

impl Outcome {
    pub fn purpose(&self) -> &Purpose {
        match self {
            Outcome::Propose(r) | Outcome::Rented(r) => &r.purpose,
            Outcome::Stopped { purpose, .. } | Outcome::Failed { purpose, .. } => purpose,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub at_ms: u64,
    #[serde(flatten)]
    pub outcome: Outcome,
}

/// The last backlog check's numbers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Check {
    pub at_ms: u64,
    pub backlog_tih: f64,
    /// Hashrate that finishes the backlog in time, TH/s.
    pub need_ths: f64,
    /// Delivered hashrate expected over that time, TH/s.
    pub have_ths: f64,
    pub gap_ths: f64,
    /// Roughly the daily budget whose half for redemptions would cover the
    /// gap (at the cheapest delivered price listed, for
    /// `finish_within_hours`), when that is more than the budget now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_for_gap_sats: Option<u64>,
}

/// What the planner remembers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// When lane 0 first started; lane i starts `i/lanes` of a lane later.
    pub origin_ms: Option<u64>,
    pub last_check: Option<Check>,
    /// The base the budget bought at the last pass, TH/s in total and per
    /// lane.
    pub base_ths: f64,
    pub lane_ths: Vec<f64>,
    /// Rentals made, kept a day past their end for the daily spend.
    pub rentals: Vec<Rental>,
    /// The last pass's proposals and stops. Extras stay until the next
    /// backlog check; lanes are worked out again every pass.
    pub proposals: Vec<Entry>,
    /// Rentals made and refused, newest last.
    pub log: Vec<Entry>,
    /// What the unspent budget would rent at the last pass, for sale.
    pub for_sale: Option<ForSale>,
    /// Held back from the daily cap for the base's renewals at the last
    /// pass.
    pub reserve_sats: u64,
}

/// What the budget still unspent would rent now ([`State::for_sale`]):
/// hashes the mine can sell against rentals it has not made yet.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ForSale {
    pub at_ms: u64,
    /// Sats the daily cap leaves for redemption rentals (after the base's
    /// renewals and redemption rentals of the last 24 h).
    pub sats_left: u64,
    /// Held back for the base's renewals.
    pub reserve_sats: u64,
    pub rigs: u32,
    pub ths: f64,
    /// What those rigs are expected to deliver, TH/s (`ths` times each
    /// one's delivery share).
    #[serde(default)]
    pub delivered_ths: f64,
    pub cost_sats: u64,
    /// Hashes those rigs deliver within `finish_within_hours`, less
    /// [`PLAN_MARGIN`].
    pub tih: f64,
}

impl State {
    /// Sats of rentals started in the 24 h before `now`.
    pub fn spent_24h(&self, now: u64) -> u64 {
        self.rentals
            .iter()
            .filter(|r| r.start_ms + DAY_MS > now)
            .map(|r| r.cost_sats)
            .sum()
    }

    pub fn running(&self, now: u64) -> impl Iterator<Item = &Rental> {
        self.rentals.iter().filter(move |r| r.running(now))
    }

    /// When the next backlog check is due.
    pub fn next_check_ms(&self, s: &Settings) -> Option<u64> {
        self.last_check
            .as_ref()
            .map(|c| c.at_ms + (s.check_every_hours * HOUR_MS as f64) as u64)
    }

    /// Whether a redemption the mine can route opened after the last
    /// backlog check, so the check should run now rather than on schedule.
    pub fn new_order(&self, inp: &Inputs) -> bool {
        let Some(c) = &self.last_check else {
            return false;
        };
        inp.orders
            .iter()
            .any(|o| o.routable && o.remaining > 0.0 && o.opened_ms.is_some_and(|t| t > c.at_ms))
    }

    /// The proposal named `worker`, if it may still be rented at `now`:
    /// under the per-rental and daily caps, on a rig not already rented.
    pub fn rentable(&self, s: &Settings, now: u64, worker: &str) -> Result<Rental, String> {
        let r = self
            .proposals
            .iter()
            .find_map(|e| match &e.outcome {
                Outcome::Propose(r) if r.worker == worker => Some(r.clone()),
                _ => None,
            })
            .ok_or_else(|| format!("no proposal {worker}"))?;
        if r.cost_sats > s.max_sats_per_rental {
            return Err(format!(
                "{} sats is over the per-rental cap of {}",
                r.cost_sats, s.max_sats_per_rental
            ));
        }
        let spent = self.spent_24h(now);
        if spent + r.cost_sats > s.max_sats_per_day {
            return Err(format!(
                "{} sats would take the last 24 h over the daily cap of {} ({spent} spent)",
                r.cost_sats, s.max_sats_per_day
            ));
        }
        if self.running(now).any(|x| x.rig_id == r.rig_id) {
            return Err(format!("rig {} is already rented", r.rig_id));
        }
        Ok(r)
    }

    /// Record proposal `r` as rented at `now`: it leaves the proposals and
    /// counts as running and spent.
    pub fn rented(&mut self, now: u64, mut r: Rental) -> Rental {
        self.proposals
            .retain(|e| !matches!(&e.outcome, Outcome::Propose(p) if p.worker == r.worker));
        r.end_ms = now + (r.hours * HOUR_MS as f64) as u64;
        r.start_ms = now;
        self.rentals.push(r.clone());
        self.push_log(Entry {
            at_ms: now,
            outcome: Outcome::Rented(r.clone()),
        });
        r
    }

    /// Count redemption rental `r`, just rented, in the last backlog check,
    /// so it stops showing the gap `r` fills until the next check. Lane
    /// rentals are counted there already (as proposals).
    pub fn count_in_check(&mut self, s: &Settings, r: &Rental) {
        let Some(c) = self.last_check.as_mut() else {
            return;
        };
        if r.purpose != Purpose::Extra || r.start_ms < c.at_ms {
            return;
        }
        let window_ms = s.finish_within_hours * HOUR_MS as f64;
        let span = r.end_ms.saturating_sub(r.start_ms) as f64;
        c.have_ths += r.ths * r.delivery * (span / window_ms).min(1.0);
        let gap = (c.need_ths - c.have_ths).max(0.0);
        c.budget_for_gap_sats = c
            .budget_for_gap_sats
            .filter(|_| gap > 0.01 && c.gap_ths > 0.0)
            .map(|b| (b as f64 * gap / c.gap_ths).ceil() as u64)
            .filter(|b| *b > s.max_sats_per_day);
        c.gap_ths = gap;
    }

    /// Record that MRR refused proposal `r`; it leaves the proposals.
    pub fn failed(&mut self, now: u64, r: &Rental, error: String) {
        self.proposals
            .retain(|e| !matches!(&e.outcome, Outcome::Propose(p) if p.worker == r.worker));
        self.push_log(Entry {
            at_ms: now,
            outcome: Outcome::Failed {
                purpose: r.purpose.clone(),
                worker: r.worker.clone(),
                ths: r.ths,
                error,
            },
        });
    }

    /// Sats of redemption rentals started in the 24 h before `now`.
    fn extra_spent_24h(&self, now: u64) -> u64 {
        self.rentals
            .iter()
            .filter(|r| r.purpose == Purpose::Extra && r.start_ms + DAY_MS > now)
            .map(|r| r.cost_sats)
            .sum()
    }

    /// TiH to sell against the budget at `now`: 0 unless Auto purchase is
    /// on (nothing rents by itself otherwise) and the last pass is at most
    /// `max_age_ms` old. Rentals made since that pass take their share
    /// off, so hashes just rented are not counted here and as a rental.
    pub fn for_sale_tih(&self, s: &Settings, now: u64, max_age_ms: u64) -> f64 {
        let Some(f) = self.for_sale.as_ref().filter(|_| s.auto) else {
            return 0.0;
        };
        if now.saturating_sub(f.at_ms) > max_age_ms || f.sats_left == 0 {
            return 0.0;
        }
        let left = s
            .max_sats_per_day
            .saturating_sub(f.reserve_sats + self.extra_spent_24h(now));
        f.tih * (left as f64 / f.sats_left as f64).min(1.0)
    }

    /// TH/s the budget would bring online at `now` ([`ForSale`]'s
    /// delivered rate), scaled like [`Self::for_sale_tih`]: 0 unless Auto
    /// purchase is on and the last pass is at most `max_age_ms` old.
    pub fn for_sale_ths(&self, s: &Settings, now: u64, max_age_ms: u64) -> f64 {
        match self.for_sale.as_ref() {
            Some(f) if f.tih > 0.0 => {
                f.delivered_ths * self.for_sale_tih(s, now, max_age_ms) / f.tih
            }
            _ => 0.0,
        }
    }

    fn push_log(&mut self, e: Entry) {
        self.log.push(e);
        if self.log.len() > LOG_KEEP {
            let drop = self.log.len() - LOG_KEEP;
            self.log.drain(..drop);
        }
    }
}

/// What the mine knows right now.
#[derive(Clone, Debug, Default)]
pub struct Inputs {
    /// Redeemed work not yet delivered, TiH.
    pub backlog_tih: f64,
    /// Hashrate on the mine's own orders now, TH/s.
    pub live_ths: f64,
    /// The mine's sale price, msat per PiH, if known.
    pub sale_msat_per_pih: Option<f64>,
    /// Open redemptions, oldest first, for planning by replay.
    pub orders: Vec<OpenOrder>,
    /// The mine's rigs now, for planning by replay.
    pub rigs: Vec<LiveRig>,
    /// The router's rules run forward (`hashu_proxy::eta`). With it and
    /// open orders, a check rents the cheapest rigs that get every order
    /// done in time; without, it rents for the backlog over
    /// `finish_within_hours`.
    pub replay: Option<Replayer>,
}

/// An open redemption.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpenOrder {
    /// Hashes redeemed in all.
    pub size: f64,
    /// Hashes still owed.
    pub remaining: f64,
    /// Redeemer's rate cap, H/s.
    pub rate_cap: Option<f64>,
    /// Seconds it has waited for a rig (0 while it has one).
    pub waited_s: f64,
    /// Has a pool the mine can reach.
    pub routable: bool,
    /// When it was opened, Unix ms (unknown: counted from now).
    pub opened_ms: Option<u64>,
}

/// A rig mining for the mine now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveRig {
    /// H/s.
    pub rate: f64,
    /// Index into [`Inputs::orders`] of the order it is on.
    pub on: Option<usize>,
    /// The miner's authorize user, once seen (`<prefix>.<rental worker>`
    /// for a rental).
    pub user: Option<String>,
}

/// A rig in a replay: here from `from_s` until `until_s` seconds from now.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanRig {
    pub rate: f64,
    pub on: Option<usize>,
    pub from_s: f64,
    pub until_s: f64,
}

/// Seconds from now until each order is filled (`None`: not within the
/// replay's horizon) with these rigs.
pub type Replayer = fn(&[OpenOrder], &[PlanRig]) -> Vec<Option<f64>>;

/// Plans aim to finish this share of `finish_within_hours` early, for
/// rentals that start late, deliver less or never show.
pub const PLAN_MARGIN: f64 = 0.15;

/// The shortest `finish_within_hours`: 1 minute. Plans take a new
/// rental as mining at once (no connect time), as the operator asked.
pub fn min_finish_within_hours() -> f64 {
    1.0 / 60.0
}

/// Picks a worker name not in the set it is given.
pub type Namer<'a> = dyn FnMut(&HashSet<String>) -> String + 'a;

struct Ctx<'a> {
    s: &'a Settings,
    listing: &'a [ListedRig],
    sale: Option<f64>,
    used: HashSet<u64>,
    spent: u64,
    /// Held back from the daily cap for the base's next renewals.
    reserve: u64,
}

impl Ctx<'_> {
    /// Cheapest fitting rig with `lo < ths <= hi`, under every limit.
    fn pick(&self, lo: f64, hi: f64, hours: f64) -> Result<(ListedRig, u64), Stop> {
        self.checked(self.pick_capped(lo, hi, hours, None)?)
    }

    /// The rig for a base rig of `ths`: within [`lane_range`], ranked by
    /// [`near_score`], under every limit.
    fn pick_lane(&self, ths: f64, hours: f64) -> Result<(ListedRig, u64), Stop> {
        let (lo, hi) = lane_range(ths);
        self.checked(self.pick_capped(lo, hi, hours, Some(ths))?)
    }

    /// The daily cap on a pick, less what is held back for the base.
    fn checked(&self, (rig, cost): (ListedRig, u64)) -> Result<(ListedRig, u64), Stop> {
        if self.spent + cost + self.reserve > self.s.max_sats_per_day {
            return Err(Stop::DailyCap {
                spent_sats: self.spent,
                cost_sats: cost,
            });
        }
        Ok((rig, cost))
    }

    /// [`Self::pick`] without the daily cap.
    /// With `near`, rigs are ranked by [`near_score`] instead of price.
    fn pick_capped(
        &self,
        lo: f64,
        hi: f64,
        hours: f64,
        near: Option<f64>,
    ) -> Result<(ListedRig, u64), Stop> {
        let mut fit: Vec<&ListedRig> = self
            .listing
            .iter()
            .filter(|r| !self.used.contains(&r.id))
            .filter(|r| r.ths > lo && r.ths <= hi && r.fits(hours))
            .filter(|r| r.ths > 0.0 && r.sats_per_th_day > 0.0)
            .collect();
        if fit.is_empty() {
            return Err(Stop::NoRig);
        }
        let rank = |r: &ListedRig| match near {
            Some(t) => near_score(r, t, self.s),
            None => r.effective_price(self.s),
        };
        fit.sort_by(|a, b| rank(a).total_cmp(&rank(b)).then(a.id.cmp(&b.id)));
        let priced: Vec<&ListedRig> = fit
            .iter()
            .copied()
            .filter(|r| r.sats_per_th_day <= self.s.max_sats_per_th_day)
            .collect();
        if priced.is_empty() {
            let cheapest = fit
                .iter()
                .map(|r| r.sats_per_th_day)
                .fold(f64::INFINITY, f64::min);
            return Err(Stop::PriceCap {
                cheapest_sats_per_th_day: cheapest,
            });
        }
        let Some((rig, cost)) = priced
            .iter()
            .map(|r| (*r, r.cost_sats(hours, self.s)))
            .find(|(_, c)| *c <= self.s.max_sats_per_rental)
        else {
            let cheapest = priced
                .iter()
                .map(|r| r.cost_sats(hours, self.s))
                .min()
                .unwrap_or(0);
            return Err(Stop::RentalCap {
                cheapest_cost_sats: cheapest,
            });
        };
        Ok((rig.clone(), cost))
    }

    /// A rig in size class `class` (`class/2 < ths <= class`); if none is
    /// listed, the next class up, and so on; then any smaller rig. A limit
    /// that stops the first class found is the answer.
    fn pick_sized(&self, class: f64, hours: f64) -> Result<(ListedRig, u64), Stop> {
        let biggest = self.listing.iter().map(|r| r.ths).fold(0.0, f64::max);
        let mut c = class;
        while c / 2.0 < biggest {
            match self.pick(c / 2.0, c, hours) {
                Err(Stop::NoRig) => c *= 2.0,
                other => return other,
            }
        }
        self.pick(0.0, class, hours)
    }

    fn rental(
        &mut self,
        purpose: Purpose,
        rig: &ListedRig,
        cost: u64,
        hours: f64,
        start: u64,
        worker: String,
    ) -> Rental {
        self.used.insert(rig.id);
        self.spent += cost;
        let price = msat_per_pih(self.s.with_fee(rig.sats_per_th_day)) / rig.delivery(self.s);
        Rental {
            purpose,
            rig_id: rig.id,
            ths: rig.ths,
            delivery: rig.delivery(self.s),
            hours,
            start_ms: start,
            end_ms: start + (hours * HOUR_MS as f64) as u64,
            cost_sats: cost,
            sats_per_th_day: rig.sats_per_th_day,
            msat_per_pih: price,
            above_sale_price: self.sale.is_some_and(|p| price > p),
            worker,
            mrr_id: None,
            pool_id: None,
            profile_id: None,
        }
    }
}

/// Base rig sizes, TH/s: `lanes` sizes, each twice the one before, adding
/// up to `total`. Empty with no base.
pub fn lane_sizes(total: f64, lanes: u32) -> Vec<f64> {
    if total.is_nan() || total <= 0.0 || lanes == 0 {
        return Vec::new();
    }
    let first = total / (2f64.powi(lanes as i32) - 1.0);
    (0..lanes).map(|i| first * 2f64.powi(i as i32)).collect()
}

/// Share of the daily budget for the base; the rest is for redemptions.
pub const BASE_SHARE: f64 = 0.5;

/// The base the daily budget buys: the most TH/s in total whose lanes'
/// rigs, as [`step`] would pick them from `listing`, fit [`BASE_SHARE`] of
/// `max_sats_per_day` a day, renewing every `lane_hours`. 0 with no lanes
/// or no rigs. (A lane renews [`HANDOVER_MS`] early, so a rolling 24 h
/// can hold one more of its rentals: [`step`] holds that back from what
/// redemption rentals may spend.)
pub fn size_base(s: &Settings, listing: &[ListedRig]) -> f64 {
    let cx = Ctx {
        s,
        listing,
        sale: None,
        used: HashSet::new(),
        spent: 0,
        reserve: 0,
    };
    let per_day = 24.0 / s.lane_hours;
    let cheapest = listing
        .iter()
        .filter(|r| r.ths > 0.0 && r.sats_per_th_day > 0.0)
        .map(|r| s.with_fee(r.sats_per_th_day))
        .fold(f64::INFINITY, f64::min);
    let budget = s.max_sats_per_day as f64 * BASE_SHARE;
    if s.lanes == 0 || budget <= 0.0 || !cheapest.is_finite() {
        return 0.0;
    }
    // Daily cost of the lanes' rigs for `total`; `None` if a lane has no rig
    // to pick.
    let cost = |total: f64| -> Option<f64> {
        let mut sum = 0.0;
        for ths in lane_sizes(total, s.lanes) {
            let (lo, hi) = lane_range(ths);
            sum += cx.pick_capped(lo, hi, s.lane_hours, Some(ths)).ok()?.1 as f64;
        }
        Some(sum * per_day)
    };
    let fits = |t: f64| cost(t).is_some_and(|c| c <= budget);
    // A lane's rig is at least its size / √2, at no less than the cheapest
    // price, so past this total the lanes cost more than the budget.
    let top = budget / (cheapest * per_day * s.lane_hours / 24.0) * std::f64::consts::SQRT_2;
    // Listings leave gaps, so cost jumps with the total: walk totals down
    // in 2 % steps and take the first that every lane can rent in budget.
    let mut t = top;
    while t >= 1.0 {
        if fits(t) {
            // Whole TH/s, rounded down, so the sizes read cleanly.
            return if fits(t.floor()) { t.floor() } else { t };
        }
        t /= 1.02;
    }
    // Nothing fits: what the budget would buy at the cheapest price, so
    // the card says which size is missing or which limit stops it.
    (budget / (cheapest * per_day * s.lane_hours / 24.0)).floor()
}

/// Base rig sizes, TH/s, by best value: the same measure that picks the
/// price grid's cheapest cell, sats per delivered hash over the whole
/// rental. Listed rigs go cheapest first (trying each of the best 50 as
/// the first, keeping the most delivered TH/s), each taken while the base's
/// rentals still fit [`BASE_SHARE`] of `max_sats_per_day` a day, renewing
/// every `lane_hours`, up to `lanes` rigs. Smallest first. When no rig
/// fits, the doubling sizes of [`size_base`], so a lane says which limit
/// stops it.
pub fn base_lanes(s: &Settings, listing: &[ListedRig]) -> Vec<f64> {
    let budget = s.max_sats_per_day as f64 * BASE_SHARE;
    if s.lanes == 0 || budget <= 0.0 {
        return Vec::new();
    }
    let per_day = 24.0 / s.lane_hours;
    let mut fit: Vec<(f64, &ListedRig, u64)> = listing
        .iter()
        .filter(|r| r.ths > 0.0 && r.sats_per_th_day > 0.0)
        .filter(|r| r.sats_per_th_day <= s.max_sats_per_th_day && r.fits(s.lane_hours))
        .map(|r| (r, r.cost_sats(s.lane_hours, s)))
        .filter(|(_, c)| *c <= s.max_sats_per_rental)
        .map(|(r, c)| (c as f64 / (r.ths * r.delivery(s)), r, c))
        .collect();
    fit.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.id.cmp(&b.1.id)));
    // Cheapest first, starting from each of the best few in turn: a
    // slightly dearer big rig can buy more hashes for the budget than the
    // cheapest one plus whatever still fits. Most delivered TH/s wins.
    let fill = |first: usize| -> (f64, Vec<f64>) {
        let mut spent = 0.0;
        let mut got = 0.0;
        let mut sizes = Vec::new();
        let order = std::iter::once(first).chain((0..fit.len()).filter(|&i| i != first));
        for i in order {
            if sizes.len() == s.lanes as usize {
                break;
            }
            let (_, r, c) = fit[i];
            let day = c as f64 * per_day;
            if spent + day <= budget {
                spent += day;
                got += r.ths * r.delivery(s);
                sizes.push(r.ths);
            }
        }
        (got, sizes)
    };
    let (_, mut sizes) = (0..fit.len().min(50))
        .map(fill)
        .fold(
            (0.0, Vec::new()),
            |best, x| if x.0 > best.0 { x } else { best },
        );
    if sizes.is_empty() {
        return lane_sizes(size_base(s, listing), s.lanes);
    }
    sizes.sort_by(f64::total_cmp);
    sizes
}

/// Rig sizes taken for a base rig of `ths`: `ths/√2 < size <= ths·√2`, so
/// the ranges of doubling neighbours meet without overlapping.
pub fn lane_range(ths: f64) -> (f64, f64) {
    (
        ths / std::f64::consts::SQRT_2,
        ths * std::f64::consts::SQRT_2,
    )
}

/// How a base rig ranks for a target of `ths`: its delivered price, raised
/// by how far its size is from the target, doubled per doubling away. A
/// rig √2 off ranks like one 41 % dearer at the right size, so base rigs
/// come out close to their doubling sizes unless a near one costs much more.
pub fn near_score(r: &ListedRig, ths: f64, s: &Settings) -> f64 {
    r.effective_price(s) * 2f64.powf((r.ths / ths).log2().abs())
}

/// Smallest power of two TH/s at or above `ths` (at least 1).
pub fn size_class(ths: f64) -> f64 {
    if ths <= 1.0 {
        1.0
    } else {
        2f64.powi(ths.log2().ceil() as i32)
    }
}

/// Late work: each order's hashes times hours past its deadline, over
/// all owed. 0 = every order in time.
fn late(orders: &[OpenOrder], finish: &[Option<f64>], deadlines: &[f64]) -> f64 {
    let all: f64 = orders.iter().map(|o| o.remaining).sum::<f64>().max(1.0);
    orders
        .iter()
        .zip(finish)
        .zip(deadlines)
        .map(|((o, f), d)| {
            let f = f.unwrap_or(f64::INFINITY);
            o.remaining * ((f - d).max(0.0) / 3_600.0).min(1e4)
        })
        .sum::<f64>()
        / all
}

/// Rentals a check may choose from: every listed rig not in use under the
/// price and per-rental caps, for its shortest length (at least 3 h) and
/// for `finish_within_hours`; in each doubling size class and length only
/// the three cheapest per delivered TH/s.
fn replay_pool(cx: &Ctx<'_>) -> Vec<(ListedRig, f64, u64)> {
    let s = cx.s;
    let mut all: Vec<(i32, u64, f64, ListedRig, f64, u64)> = Vec::new();
    for r in cx.listing {
        if cx.used.contains(&r.id)
            || r.ths <= 0.0
            || r.sats_per_th_day <= 0.0
            || r.sats_per_th_day > s.max_sats_per_th_day
        {
            continue;
        }
        let mut lens = vec![r.min_hours.max(3.0)];
        if s.finish_within_hours > r.min_hours {
            lens.push(s.finish_within_hours);
        }
        for h in lens {
            if !r.fits(h) || h > 24.0 {
                continue;
            }
            let cost = r.cost_sats(h, s);
            if cost > s.max_sats_per_rental {
                continue;
            }
            let class = r.ths.log2().ceil() as i32;
            all.push((
                class,
                (h * 60.0) as u64,
                r.effective_price(s),
                r.clone(),
                h,
                cost,
            ));
        }
    }
    all.sort_by(|a, b| {
        (a.0, a.1)
            .cmp(&(b.0, b.1))
            .then(a.2.total_cmp(&b.2))
            .then(a.3.id.cmp(&b.3.id))
    });
    let mut out = Vec::new();
    let mut last = (i32::MIN, 0u64, 0);
    for (class, h, _, r, hours, cost) in all {
        if (class, h) != (last.0, last.1) {
            last = (class, h, 0);
        }
        if last.2 < 3 {
            out.push((r, hours, cost));
            last.2 += 1;
        }
    }
    out
}

/// The rigs a replay starts from: those mining now (a rental among them
/// leaves when it ends; lanes are renewed, so they stay) and rentals not
/// mining yet, which join when they connect.
fn plan_base(st: &State, now: u64, inp: &Inputs) -> Vec<PlanRig> {
    let running: Vec<&Rental> = st.running(now).collect();
    let mut base: Vec<PlanRig> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for r in &inp.rigs {
        let rental = r.user.as_deref().and_then(|u| {
            let w = u.rsplit('.').next().unwrap_or(u);
            running.iter().find(|x| x.worker == w)
        });
        let until_s = match rental {
            Some(x) => {
                seen.insert(x.worker.as_str());
                match x.purpose {
                    Purpose::Lane { .. } => f64::INFINITY,
                    Purpose::Extra => (x.end_ms.saturating_sub(now)) as f64 / 1_000.0,
                }
            }
            None => f64::INFINITY,
        };
        base.push(PlanRig {
            rate: r.rate,
            on: r.on,
            from_s: 0.0,
            until_s,
        });
    }
    for x in &running {
        if seen.contains(x.worker.as_str()) {
            continue;
        }
        let from = (x.start_ms + CONNECT_MS).saturating_sub(now) as f64 / 1_000.0;
        let until = match x.purpose {
            Purpose::Lane { .. } => f64::INFINITY,
            Purpose::Extra => x.end_ms.saturating_sub(now) as f64 / 1_000.0,
        };
        base.push(PlanRig {
            rate: x.ths * x.delivery * 1e12,
            on: None,
            from_s: from,
            until_s: until,
        });
    }
    base
}

/// A rig rented now for `hours`, taken as mining at once: plans ignore
/// the time a rental takes to connect.
fn rented_rig(s: &Settings, r: &ListedRig, hours: f64) -> PlanRig {
    PlanRig {
        rate: r.ths * r.delivery(s) * 1e12,
        on: None,
        from_s: 0.0,
        until_s: hours * 3_600.0,
    }
}

/// The rentals for open orders by replay: add rigs cheapest per delivered
/// TH·h first, each kept only if it cuts late work, until every order
/// finishes [`PLAN_MARGIN`] inside `finish_within_hours` of opening; then
/// drop rentals not needed, dearest first, and swap each for a cheaper one
/// that still works. Within the daily cap and `max_extra_rigs`.
fn replay_plan(
    cx: &Ctx<'_>,
    st: &State,
    now: u64,
    inp: &Inputs,
    replay: Replayer,
) -> Vec<(ListedRig, f64, u64)> {
    let window_s = cx.s.finish_within_hours * 3_600.0 * (1.0 - PLAN_MARGIN);
    let deadlines: Vec<f64> = inp
        .orders
        .iter()
        .map(|o| match o.opened_ms {
            Some(t) => (t as f64 - now as f64) / 1_000.0 + window_s,
            None => window_s,
        })
        .collect();
    plan_for(cx, st, now, inp, replay, &deadlines)
}

/// [`replay_plan`] with each order's deadline given, seconds from now
/// (infinite: never late).
fn plan_for(
    cx: &Ctx<'_>,
    st: &State,
    now: u64,
    inp: &Inputs,
    replay: Replayer,
    deadlines: &[f64],
) -> Vec<(ListedRig, f64, u64)> {
    let s = cx.s;
    let base = plan_base(st, now, inp);
    let pool = replay_pool(cx);
    let eval = |picked: &[usize]| -> f64 {
        let mut rigs = base.clone();
        rigs.extend(
            picked
                .iter()
                .map(|i| rented_rig(s, &pool[*i].0, pool[*i].1)),
        );
        late(&inp.orders, &replay(&inp.orders, &rigs), deadlines)
    };
    let budget = s.max_sats_per_day.saturating_sub(cx.spent + cx.reserve);
    let cost = |p: &[usize]| pool_cost(&pool, p);
    let mut order: Vec<usize> = (0..pool.len()).collect();
    let per_hash = |i: usize| {
        let (r, h, c) = &pool[i];
        *c as f64 / (r.ths * r.delivery(s) * h)
    };
    // Ties (one rig at two lengths): the longer first; trimming drops
    // what isn't needed.
    order.sort_by(|a, b| {
        per_hash(*a)
            .total_cmp(&per_hash(*b))
            .then(pool[*b].1.total_cmp(&pool[*a].1))
            .then(a.cmp(b))
    });
    let mut picked: Vec<usize> = Vec::new();
    let mut cur = eval(&picked);
    for i in order {
        if cur == 0.0 || picked.len() >= s.max_extra_rigs as usize {
            break;
        }
        if picked.iter().any(|p| pool[*p].0.id == pool[i].0.id)
            || cost(&picked) + pool[i].2 > budget
        {
            continue;
        }
        picked.push(i);
        let l = eval(&picked);
        if l < cur - 1e-12 {
            cur = l;
        } else {
            picked.pop();
        }
    }
    if cur == 0.0 {
        picked.sort_by(|a, b| pool[*b].2.cmp(&pool[*a].2));
        let mut k = 0;
        while k < picked.len() {
            let x = picked.remove(k);
            if eval(&picked) > 0.0 {
                picked.insert(k, x);
                k += 1;
            }
        }
        for k in 0..picked.len() {
            let mut cheaper: Vec<usize> = (0..pool.len())
                .filter(|c| pool[*c].2 < pool[picked[k]].2)
                .filter(|c| !picked.iter().any(|p| pool[*p].0.id == pool[*c].0.id))
                .collect();
            cheaper.sort_by(|a, b| pool[*a].2.cmp(&pool[*b].2).then(a.cmp(b)));
            for c in cheaper {
                let old = std::mem::replace(&mut picked[k], c);
                if eval(&picked) == 0.0 {
                    break;
                }
                picked[k] = old;
            }
        }
    }
    picked.into_iter().map(|i| pool[i].clone()).collect()
}

/// What the budget left for redemptions would rent now: rigs cheapest per
/// delivered hash first, each under the price and per-rental caps and
/// cheaper per hash than `sale` (msat per PiH), at most `max_extra_rigs`,
/// within the daily cap. Counts what they deliver within
/// `finish_within_hours`, less [`PLAN_MARGIN`].
fn for_sale(cx: &Ctx<'_>, now: u64, sale: f64) -> ForSale {
    let s = cx.s;
    let sats_left = s.max_sats_per_day.saturating_sub(cx.spent + cx.reserve);
    // Each listed rig not in use, under the price cap, for
    // `finish_within_hours` (or its shortest length if that is longer).
    let mut pool: Vec<(f64, ListedRig, f64, u64)> = cx
        .listing
        .iter()
        .filter(|r| !cx.used.contains(&r.id) && r.ths > 0.0 && r.sats_per_th_day > 0.0)
        .filter(|r| r.sats_per_th_day <= s.max_sats_per_th_day)
        .filter_map(|r| {
            let hours = if r.fits(s.finish_within_hours) {
                s.finish_within_hours
            } else {
                r.min_hours.max(3.0)
            };
            if !r.fits(hours) || hours > 24.0 {
                return None;
            }
            let cost = r.cost_sats(hours, s);
            let delivered = r.ths * r.delivery(s) * hours.min(s.finish_within_hours);
            let per_pih = cost as f64 * 1_000.0 / (delivered * 3_600e12 / PIH);
            (cost <= s.max_sats_per_rental && per_pih <= sale)
                .then(|| (per_pih, r.clone(), delivered, cost))
        })
        .collect();
    pool.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.id.cmp(&b.1.id)));
    let mut out = ForSale {
        at_ms: now,
        sats_left,
        reserve_sats: cx.reserve,
        ..ForSale::default()
    };
    let mut used: HashSet<u64> = HashSet::new();
    let mut thh = 0.0;
    for (_, r, delivered, cost) in pool {
        if out.rigs >= s.max_extra_rigs {
            break;
        }
        if out.cost_sats + cost > sats_left || !used.insert(r.id) {
            continue;
        }
        out.rigs += 1;
        out.ths += r.ths;
        out.delivered_ths += r.ths * r.delivery(s);
        out.cost_sats += cost;
        thh += delivered;
    }
    out.tih = thh * 3_600e12 / TIH * (1.0 - PLAN_MARGIN);
    out
}

fn pool_cost(pool: &[(ListedRig, f64, u64)], picked: &[usize]) -> u64 {
    picked.iter().map(|i| pool[*i].2).sum()
}

/// Purchase sizes the planned price is worked out for, PiH: 1, 2, 4, …,
/// 32,768.
pub const PRICE_SIZES_PIH: [f64; 16] = [
    1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0, 1_024.0, 2_048.0, 4_096.0, 8_192.0,
    16_384.0, 32_768.0,
];

/// What the planner would rent if a purchase of `tih` were redeemed at
/// once ([`price_curve`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PricePoint {
    pub tih: f64,
    /// Those rentals' cost per hash they deliver, MRR's fee included, msat
    /// per PiH. `None`: nothing to rent (the rigs there finish it in time)
    /// or nothing the limits allow.
    pub msat_per_pih: Option<f64>,
    pub rigs: u32,
    pub ths: f64,
    pub cost_sats: u64,
    /// Seconds from now until that purchase, redeemed now, is filled with
    /// the rigs there and these rentals, under the router's rules. `None`:
    /// not within the replay's horizon.
    #[serde(default)]
    pub finish_s: Option<f64>,
}

/// The planned price by purchase size, smallest first.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PriceCurve {
    pub at_ms: u64,
    pub points: Vec<PricePoint>,
}

impl PriceCurve {
    /// The planned price for a purchase of `tih`: that of the smallest size
    /// at or above it (the largest past the end).
    pub fn at(&self, tih: f64) -> Option<f64> {
        self.points
            .iter()
            .find(|p| p.tih >= tih)
            .or(self.points.last())
            .and_then(|p| p.msat_per_pih)
    }

    /// When a purchase of `tih` redeemed now would be filled with what the
    /// planner rents for it: that of the smallest size at or above it (a
    /// bigger order with its own rentals; never sooner than `tih` would
    /// be). `None` past the largest size.
    pub fn finish_s(&self, tih: f64) -> Option<f64> {
        self.points
            .iter()
            .find(|p| p.tih >= tih)
            .and_then(|p| p.finish_s)
    }
}

/// The planned price at `now`: for each of [`PRICE_SIZES_PIH`], the
/// rentals [`replay_plan`] would pick if a purchase that size were
/// redeemed now, on top of the open orders, and what they cost per hash
/// they deliver. Under the same limits as a backlog check, and the budget
/// the last pass ([`step`]) left. The sale price plays no part, so it can
/// follow this. `None` without a replay.
pub fn price_curve(
    s: &Settings,
    st: &State,
    now: u64,
    inp: &Inputs,
    listing: &[ListedRig],
) -> Option<PriceCurve> {
    let replay = inp.replay?;
    let cx = Ctx {
        s,
        listing,
        sale: None,
        used: st.running(now).map(|r| r.rig_id).collect(),
        spent: st.extra_spent_24h(now),
        reserve: st.reserve_sats,
    };
    let points = PRICE_SIZES_PIH
        .iter()
        .map(|pih| {
            let hashes = pih * PIH;
            let mut with = inp.clone();
            with.orders.push(OpenOrder {
                size: hashes,
                remaining: hashes,
                routable: true,
                opened_ms: Some(now),
                ..OpenOrder::default()
            });
            let plan = replay_plan(&cx, st, now, &with, replay);
            let mut rigs = plan_base(st, now, &with);
            rigs.extend(plan.iter().map(|(r, h, _)| rented_rig(s, r, *h)));
            let finish_s = replay(&with.orders, &rigs).last().copied().flatten();
            let cost: u64 = plan.iter().map(|(_, _, c)| c).sum();
            let delivered: f64 = plan
                .iter()
                .map(|(r, h, _)| r.ths * r.delivery(s) * 1e12 * h * 3_600.0)
                .sum();
            PricePoint {
                tih: hashes / TIH,
                msat_per_pih: (delivered > 0.0)
                    .then_some(cost as f64 * 1_000.0 / (delivered / PIH)),
                rigs: plan.len() as u32,
                ths: plan.iter().map(|(r, _, _)| r.ths).sum(),
                cost_sats: cost,
                finish_s,
            }
        })
        .collect();
    Some(PriceCurve { at_ms: now, points })
}

/// Finish targets the price surface is worked out for, hours: 1 min to
/// 24 h, each about twice the last, plus 3 h (MRR's shortest rental).
pub const SURFACE_HOURS: [f64; 13] = [
    1.0 / 60.0,
    2.0 / 60.0,
    4.0 / 60.0,
    8.0 / 60.0,
    0.25,
    0.5,
    1.0,
    2.0,
    3.0,
    4.0,
    8.0,
    16.0,
    24.0,
];

/// Order sizes the price surface is worked out for, PiH: the 1 PiH
/// redemption floor, doubling to 4,096.
pub const SURFACE_SIZES_PIH: [f64; 13] = [
    1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0, 1_024.0, 2_048.0, 4_096.0,
];

/// What one cell of the price surface says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellKind {
    /// Shorter than a rental needs to connect and mine
    /// ([`min_finish_within_hours`]), and the rigs there can't finish it:
    /// not planned.
    TooSoon,
    /// The rigs there finish it in time; nothing to rent.
    Own,
    /// Rentals get it done in time.
    Rent,
    /// Not in time under the limits (daily budget, caps, rigs listed).
    Over,
}

/// One order size and finish target.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceCell {
    pub kind: CellKind,
    pub rigs: u32,
    pub ths: f64,
    /// The rentals' cost, MRR's fee included.
    pub cost_sats: u64,
    /// Rented hashes past the order's size, PiH: they mine the default
    /// pool. Counts the whole order as mined by rentals, so never more
    /// than there will be.
    pub leftover_pih: f64,
    /// The order's PiH left for the mine's own rigs (rentals mine first),
    /// valued at the hashprice in `sats_per_pih`.
    #[serde(default)]
    pub own_pih: f64,
    /// Per PiH ordered: `cost_sats` plus `own_pih` at the hashprice
    /// (`Own`: the hashprice). `None` for `Own` with no hashprice.
    pub sats_per_pih: Option<f64>,
    /// The same less the leftover at the hashprice, when there is one.
    pub net_sats_per_pih: Option<f64>,
    /// Seconds from now until the order is filled (`None`: not within the
    /// replay's horizon, or not planned).
    pub finish_s: Option<f64>,
}

/// An order the own rigs fill: all of it at the hashprice, if known.
fn own_cell(cell: &mut SurfaceCell, pih: f64, hashprice: Option<f64>) {
    cell.own_pih = pih;
    cell.sats_per_pih = hashprice.map(|m| m / 1_000.0);
    cell.net_sats_per_pih = cell.sats_per_pih;
}

/// Rental cost by order size (rows, [`SURFACE_SIZES_PIH`]) and finish
/// target (columns, [`SURFACE_HOURS`]), before markup.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PriceSurface {
    pub at_ms: u64,
    pub sizes_pih: Vec<f64>,
    pub hours: Vec<f64>,
    pub cells: Vec<Vec<SurfaceCell>>,
    /// What leftover hashes were valued at, msat per PiH.
    pub hashprice_msat_per_pih: Option<f64>,
    /// How long plans give a new rental to connect, seconds: now 0.
    pub connect_s: f64,
    /// The operator's Finish within: only targets up to it set a size's
    /// price.
    #[serde(default)]
    pub finish_within_hours: Option<f64>,
    /// Each size's price, sats per PiH ([`row_prices`]).
    #[serde(default)]
    pub row_sats_per_pih: Vec<Option<f64>>,
    /// What hashes from rigs already mining here are priced at, msat per
    /// PiH ([`own_price`]).
    #[serde(default)]
    pub own_msat_per_pih: Option<f64>,
}

/// Cost per delivered hash of the best-value rental on the listing, msat
/// per PiH: what base renting would pick ([`base_lanes`]), for
/// `lane_hours`, with the fee, under the price and per-rental caps.
pub fn best_value_msat_per_pih(s: &Settings, listing: &[ListedRig]) -> Option<f64> {
    listing
        .iter()
        .filter(|r| r.ths > 0.0 && r.sats_per_th_day > 0.0)
        .filter(|r| r.sats_per_th_day <= s.max_sats_per_th_day && r.fits(s.lane_hours))
        .map(|r| (r, r.cost_sats(s.lane_hours, s)))
        .filter(|(_, c)| *c <= s.max_sats_per_rental)
        .map(|(r, c)| {
            let pih = r.ths * 1e12 * r.delivery(s) * s.lane_hours * 3_600.0 / PIH;
            c as f64 * 1_000.0 / pih
        })
        .min_by(f64::total_cmp)
}

/// Price of a hash from rigs already mining here, msat per PiH: what the
/// running rentals cost per hash (with none running, the best-value rental
/// on the listing), never under the hashprice.
pub fn own_price(hashprice: Option<f64>, rentals: Option<f64>) -> Option<f64> {
    match (hashprice, rentals) {
        (Some(h), Some(r)) => Some(h.max(r)),
        (h, r) => h.or(r),
    }
}

/// Each size's price, sats per PiH: the hashprice where the own rigs fill
/// it within `cap` hours (nothing is rented for it); else its cheapest
/// rented cell within `cap`, a rental the mine could place; else `None`.
fn row_prices(
    cells: &[Vec<SurfaceCell>],
    hours: &[f64],
    cap: f64,
    hashprice: Option<f64>,
) -> Vec<Option<f64>> {
    let within = |row: &Vec<SurfaceCell>, kind: CellKind| -> Vec<f64> {
        row.iter()
            .zip(hours)
            .filter(|(c, h)| c.kind == kind && **h <= cap + 1e-9)
            .filter_map(|(c, _)| c.sats_per_pih)
            .collect()
    };
    let hp = hashprice.map(|m| m / 1_000.0);
    cells
        .iter()
        .map(|row| {
            let own = !within(row, CellKind::Own).is_empty();
            own.then_some(hp).flatten().or_else(|| {
                within(row, CellKind::Rent)
                    .into_iter()
                    .min_by(f64::total_cmp)
            })
        })
        .collect()
}

impl PriceSurface {
    /// The price for a purchase of `tih`, msat per PiH: that of the
    /// smallest size at or above it ([`row_prices`]). `None` past the
    /// largest size or when that size has no price.
    pub fn best_msat_per_pih(&self, tih: f64) -> Option<f64> {
        let row = self
            .sizes_pih
            .iter()
            .position(|pih| pih * PIH / TIH >= tih - 1e-9)?;
        self.row_sats_per_pih
            .get(row)
            .copied()
            .flatten()
            .map(|v| v * 1_000.0)
    }
}

/// For each size and finish target, the rentals [`replay_plan`] would pick
/// for one more order that size redeemed now, under the limits and the
/// budget the last pass left. Open orders keep their share of the rigs
/// but call for no rentals here, so each cell prices only the new order.
/// `hashprice` (msat per PiH) values the leftover; hashes from rigs already
/// here are priced at [`own_price`] of it and `rentals`, what the running
/// rentals cost per hash (`None` with none running: the listing's best
/// value, [`best_value_msat_per_pih`]). `None` without a replay.
#[allow(clippy::too_many_arguments)]
pub fn price_surface(
    s: &Settings,
    st: &State,
    now: u64,
    inp: &Inputs,
    listing: &[ListedRig],
    hashprice: Option<f64>,
    rentals: Option<f64>,
) -> Option<PriceSurface> {
    let replay = inp.replay?;
    let own = own_price(
        hashprice,
        rentals.or_else(|| best_value_msat_per_pih(s, listing)),
    );
    let used: HashSet<u64> = st.running(now).map(|r| r.rig_id).collect();
    let cells: Vec<Vec<SurfaceCell>> = SURFACE_SIZES_PIH
        .iter()
        .map(|pih| {
            let hashes = pih * PIH;
            let mut with = inp.clone();
            with.orders.push(OpenOrder {
                size: hashes,
                remaining: hashes,
                routable: true,
                opened_ms: Some(now),
                ..OpenOrder::default()
            });
            let mut row: Vec<SurfaceCell> = SURFACE_HOURS
                .iter()
                .map(|h| {
                    let mut cell = SurfaceCell {
                        kind: CellKind::TooSoon,
                        rigs: 0,
                        ths: 0.0,
                        cost_sats: 0,
                        leftover_pih: 0.0,
                        own_pih: 0.0,
                        sats_per_pih: None,
                        net_sats_per_pih: None,
                        finish_s: None,
                    };
                    let s = Settings {
                        finish_within_hours: *h,
                        ..s.clone()
                    };
                    let cx = Ctx {
                        s: &s,
                        listing,
                        sale: None,
                        used: used.clone(),
                        spent: st.extra_spent_24h(now),
                        reserve: st.reserve_sats,
                    };
                    let mut deadlines = vec![f64::INFINITY; with.orders.len()];
                    *deadlines.last_mut().unwrap() = h * 3_600.0 * (1.0 - PLAN_MARGIN);
                    let plan = plan_for(&cx, st, now, &with, replay, &deadlines);
                    let mut rigs = plan_base(st, now, &with);
                    rigs.extend(plan.iter().map(|(r, hh, _)| rented_rig(&s, r, *hh)));
                    cell.finish_s = replay(&with.orders, &rigs).last().copied().flatten();
                    cell.rigs = plan.len() as u32;
                    cell.ths = plan.iter().map(|(r, _, _)| r.ths).sum();
                    cell.cost_sats = plan.iter().map(|(_, _, c)| c).sum();
                    let delivered: f64 = plan
                        .iter()
                        .map(|(r, hh, _)| r.ths * r.delivery(&s) * 1e12 * hh * 3_600.0)
                        .sum::<f64>()
                        / PIH;
                    cell.leftover_pih = (delivered - pih).max(0.0);
                    let met = cell.finish_s.is_some_and(|f| f <= h * 3_600.0);
                    cell.kind = match (met, plan.is_empty()) {
                        (false, _) => CellKind::Over,
                        (true, true) => CellKind::Own,
                        (true, false) => CellKind::Rent,
                    };
                    if cell.kind == CellKind::Own {
                        own_cell(&mut cell, *pih, own);
                    }
                    if cell.kind == CellKind::Rent {
                        cell.own_pih = (pih - delivered).max(0.0);
                        let hp = hashprice.map(|m| m / 1_000.0);
                        let mine = own.map(|m| m / 1_000.0);
                        let gross =
                            (cell.cost_sats as f64 + cell.own_pih * mine.unwrap_or(0.0)) / pih;
                        cell.sats_per_pih = Some(gross);
                        cell.net_sats_per_pih = hp.map(|hp| gross - cell.leftover_pih * hp / pih);
                    }
                    cell
                })
                .collect();
            carry_sooner_plans(&mut row);
            row
        })
        .collect();
    Some(PriceSurface {
        at_ms: now,
        sizes_pih: SURFACE_SIZES_PIH.to_vec(),
        hours: SURFACE_HOURS.to_vec(),
        hashprice_msat_per_pih: hashprice,
        connect_s: 0.0,
        finish_within_hours: Some(s.finish_within_hours),
        row_sats_per_pih: row_prices(&cells, &SURFACE_HOURS, s.finish_within_hours, own),
        own_msat_per_pih: own,
        cells,
    })
}

/// A plan that finishes by a sooner target also finishes by a later one, so
/// a later target never shows a dearer or missing plan: the planner picks
/// rigs by price per delivered hash, not by the order's cost, and can pick
/// worse for a looser deadline.
fn carry_sooner_plans(row: &mut [SurfaceCell]) {
    for j in 1..row.len() {
        let (prev, cur) = (&row[j - 1], &row[j]);
        let better = match (prev.kind, cur.kind) {
            (CellKind::Own, CellKind::Own) => false,
            (CellKind::Own | CellKind::Rent, CellKind::Over | CellKind::TooSoon) => true,
            (CellKind::Rent, CellKind::Rent) => {
                prev.sats_per_pih.unwrap_or(f64::INFINITY)
                    < cur.sats_per_pih.unwrap_or(f64::INFINITY)
            }
            _ => false,
        };
        if better {
            row[j] = row[j - 1].clone();
        }
    }
}

/// One planning pass at `now`: replaces [`State::proposals`] and returns
/// them. Lanes whose rental ends within [`HANDOVER_MS`] (or that have none)
/// get a proposal; a due backlog check proposes extras for the gap.
pub fn step(
    s: &Settings,
    st: &mut State,
    now: u64,
    inp: &Inputs,
    listing: &[ListedRig],
    namer: &mut Namer<'_>,
) -> Vec<Entry> {
    st.rentals.retain(|r| r.end_ms + DAY_MS > now);
    let origin = *st.origin_ms.get_or_insert(now);
    let due = st.next_check_ms(s).is_none_or(|t| now >= t) || st.new_order(inp);
    // Extras from the last check stay until the next one.
    let kept: Vec<Entry> = if due {
        Vec::new()
    } else {
        st.proposals
            .iter()
            .filter(|e| *e.outcome.purpose() == Purpose::Extra)
            .cloned()
            .collect()
    };
    let kept_rentals = || {
        kept.iter().filter_map(|e| match &e.outcome {
            Outcome::Propose(r) => Some(r),
            _ => None,
        })
    };
    let mut cx = Ctx {
        s,
        listing,
        sale: inp.sale_msat_per_pih,
        used: st
            .running(now)
            .map(|r| r.rig_id)
            .chain(kept_rentals().map(|r| r.rig_id))
            .collect(),
        spent: st.spent_24h(now) + kept_rentals().map(|r| r.cost_sats).sum::<u64>(),
        reserve: 0,
    };
    let mut names: HashSet<String> = st
        .rentals
        .iter()
        .map(|r| r.worker.clone())
        .chain(kept_rentals().map(|r| r.worker.clone()))
        .collect();
    let mut out = Vec::new();
    let add = |purpose: Purpose, wanted: f64, got: Result<Rental, Stop>, out: &mut Vec<Entry>| {
        out.push(Entry {
            at_ms: now,
            outcome: match got {
                Ok(r) => Outcome::Propose(r),
                Err(stop) => Outcome::Stopped {
                    purpose,
                    wanted_ths: wanted,
                    stop,
                },
            },
        });
    };

    // Base lanes.
    let sizes = base_lanes(s, listing);
    st.base_ths = sizes.iter().sum();
    st.lane_ths = sizes.clone();
    if !sizes.is_empty() {
        let n = sizes.len() as u32;
        let stagger = s.lane_hours * HOUR_MS as f64 / n as f64;
        for lane in 0..n {
            let lane_ths = sizes[lane as usize];
            if now < origin + (lane as f64 * stagger) as u64 {
                continue;
            }
            let purpose = Purpose::Lane { lane };
            let last_end = st
                .rentals
                .iter()
                .filter(|r| r.purpose == purpose)
                .map(|r| r.end_ms)
                .max();
            if last_end.is_some_and(|end| end > now + HANDOVER_MS) {
                continue;
            }
            let got = cx.pick_lane(lane_ths, s.lane_hours).map(|(rig, cost)| {
                let w = namer(&names);
                names.insert(w.clone());
                cx.rental(purpose.clone(), &rig, cost, s.lane_hours, now, w)
            });
            add(purpose, lane_ths, got, &mut out);
        }
    }
    let mut extras = Vec::new();
    // Redemption rentals count only their own spend, against the daily cap
    // less the most the base can start in a rolling 24 h: a lane renews
    // HANDOVER_MS early, so a day can hold one more of its rentals than
    // 24 / lane_hours. So the base never waits on them.
    let lane_ms = s.lane_hours * HOUR_MS as f64 - HANDOVER_MS as f64;
    let starts = (DAY_MS as f64 / lane_ms.max(1.0)).ceil() as u64;
    let renewal: u64 = sizes
        .iter()
        .filter_map(|&ths| {
            let (lo, hi) = lane_range(ths);
            cx.pick_capped(lo, hi, s.lane_hours, Some(ths)).ok()
        })
        .map(|(_, c)| c)
        .sum();
    cx.reserve = renewal * starts;
    st.reserve_sats = cx.reserve;
    cx.spent = st
        .rentals
        .iter()
        .filter(|r| r.purpose == Purpose::Extra && r.start_ms + DAY_MS > now)
        .map(|r| r.cost_sats)
        .sum::<u64>()
        + kept_rentals().map(|r| r.cost_sats).sum::<u64>();
    // What the rest of the budget would rent, before this pass's extras:
    // rented, they count as rentals instead.
    st.for_sale = inp.sale_msat_per_pih.map(|sale| {
        let spent = cx.spent;
        cx.spent = st.extra_spent_24h(now);
        let f = for_sale(&cx, now, sale);
        cx.spent = spent;
        f
    });

    // Backlog check.
    if due {
        let window_ms = s.finish_within_hours * HOUR_MS as f64;
        let need = inp.backlog_tih * TIH / (window_ms / 1_000.0) / 1e12;
        let share = |r: &Rental, from: u64, end: u64| {
            let span = end.saturating_sub(from) as f64;
            r.ths * r.delivery * (span / window_ms).min(1.0)
        };
        // Live hashrate, rentals too new to be mining yet, and this pass's
        // lane proposals.
        let have = inp.live_ths
            + st.running(now)
                .filter(|r| r.start_ms + CONNECT_MS > now)
                .map(|r| share(r, now, r.end_ms))
                .sum::<f64>()
            + out
                .iter()
                .filter_map(|e| match &e.outcome {
                    Outcome::Propose(r) => Some(share(r, r.start_ms, r.end_ms)),
                    _ => None,
                })
                .sum::<f64>();
        let gap = need - have;
        // Cheapest delivered price with the fee, sats per TH/s per day.
        let going = listing
            .iter()
            .filter(|r| r.ths > 0.0 && r.sats_per_th_day > 0.0)
            .filter(|r| r.sats_per_th_day <= s.max_sats_per_th_day)
            .map(|r| s.with_fee(r.effective_price(s)))
            .fold(f64::INFINITY, f64::min);
        let budget_for_gap_sats = (gap > 0.01 && going.is_finite())
            .then(|| {
                let sats = gap * going * s.finish_within_hours / 24.0;
                (sats / (1.0 - BASE_SHARE)).ceil() as u64
            })
            .filter(|b| *b > s.max_sats_per_day);
        st.last_check = Some(Check {
            at_ms: now,
            backlog_tih: inp.backlog_tih,
            need_ths: need,
            have_ths: have,
            gap_ths: gap.max(0.0),
            budget_for_gap_sats,
        });
        let by_replay = inp
            .replay
            .filter(|_| inp.orders.iter().any(|o| o.routable && o.remaining > 0.0));
        if let Some(replay) = by_replay {
            for (rig, hours, cost) in replay_plan(&cx, st, now, inp, replay) {
                let w = namer(&names);
                names.insert(w.clone());
                let r = cx.rental(Purpose::Extra, &rig, cost, hours, now, w);
                add(Purpose::Extra, rig.ths, Ok(r), &mut extras);
            }
        }
        let mut left = if by_replay.is_some() { 0.0 } else { gap };
        let mut n = 0;
        while left > 0.01 && n < s.max_extra_rigs {
            let per = left / (s.max_extra_rigs - n) as f64;
            let class = size_class(per);
            let hours = s.finish_within_hours;
            let got = cx.pick_sized(class, hours).map(|(rig, cost)| {
                let w = namer(&names);
                names.insert(w.clone());
                cx.rental(Purpose::Extra, &rig, cost, hours, now, w)
            });
            match got {
                Ok(r) => {
                    left -= r.ths * r.delivery;
                    add(Purpose::Extra, class, Ok(r), &mut extras);
                    n += 1;
                }
                Err(stop) => {
                    add(Purpose::Extra, left, Err(stop), &mut extras);
                    break;
                }
            }
        }
    }

    out.extend(kept);
    out.extend(extras);
    st.proposals = out.clone();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rig(id: u64, ths: f64, price: f64) -> ListedRig {
        ListedRig {
            id,
            ths,
            sats_per_th_day: price,
            min_hours: 3.0,
            max_hours: 24.0,
            rpi: Some(100.0),
        }
    }

    fn on() -> Settings {
        Settings::default()
    }

    /// Rent every proposal of a pass, as the operator would.
    fn rent_all(st: &mut State, now: u64, e: &[Entry]) {
        for r in rents(e) {
            st.rented(now, r.clone());
        }
    }

    fn namer() -> impl FnMut(&HashSet<String>) -> String {
        let mut i = 0;
        move |taken: &HashSet<String>| loop {
            i += 1;
            let w = format!("mrr-w{i}");
            if !taken.contains(&w) {
                return w;
            }
        }
    }

    fn rents(e: &[Entry]) -> Vec<&Rental> {
        e.iter()
            .filter_map(|e| match &e.outcome {
                Outcome::Propose(r) => Some(r),
                _ => None,
            })
            .collect()
    }

    fn stops(e: &[Entry]) -> Vec<&Stop> {
        e.iter()
            .filter_map(|e| match &e.outcome {
                Outcome::Stopped { stop, .. } => Some(stop),
                _ => None,
            })
            .collect()
    }

    fn market() -> Vec<ListedRig> {
        let mut v: Vec<ListedRig> = (0..20).map(|i| rig(100 + i, 32.0, 62.8)).collect();
        v.extend((0..20).map(|i| rig(200 + i, 8.0 * (1 + i % 4) as f64, 95.0)));
        v.push(rig(300, 190.0, 51.9));
        v
    }

    #[test]
    fn defaults_are_asher_s_limits_and_ask_first() {
        let s = Settings::default();
        assert!(!s.auto);
        assert_eq!(s.max_sats_per_day, 15_000);
        assert_eq!(s.max_sats_per_rental, 3_000);
        // No base: the whole budget is for redemptions.
        assert_eq!(s.lanes, 0);
        assert!(s.validate().is_ok());
    }

    #[test]
    fn validate_names_the_bad_setting() {
        let bad = |f: fn(&mut Settings)| {
            let mut s = Settings::default();
            f(&mut s);
            s.validate().unwrap_err()
        };
        assert!(bad(|s| s.lane_hours = 0.0).contains("lane_hours"));
        assert!(bad(|s| s.check_every_hours = 30.0).contains("check_every"));
        assert!(bad(|s| s.finish_within_hours = f64::NAN).contains("finish_within"));
        // Plans ignore connect time: down to 1 minute.
        assert_eq!(min_finish_within_hours(), 1.0 / 60.0);
        assert!(bad(|s| s.finish_within_hours = 0.5 / 60.0).contains("at least 1 minute"));
        let s = Settings {
            finish_within_hours: min_finish_within_hours(),
            ..Settings::default()
        };
        assert_eq!(s.validate(), Ok(()));
        assert!(bad(|s| s.lanes = 11).contains("lanes"));
        assert!(bad(|s| s.max_extra_rigs = 51).contains("max_extra_rigs"));
        assert!(bad(|s| s.max_sats_per_th_day = 0.0).contains("max_sats_per_th_day"));
        assert!(bad(|s| s.fee_bps = 10_001).contains("fee_bps"));
        assert!(bad(|s| s.new_rig_delivery = 0.0).contains("new_rig_delivery"));
    }

    #[test]
    fn proposals_wait_until_rented() {
        let s = Settings { lanes: 1, ..on() };
        let mut st = State::default();
        let m = market();
        let mut n = namer();
        let e = step(&s, &mut st, 0, &Inputs::default(), &m, &mut n);
        assert_eq!(rents(&e).len(), 1);
        assert!(st.rentals.is_empty() && st.log.is_empty());
        assert_eq!(st.spent_24h(1), 0);
        // Not rented: proposed again next pass, under a new name.
        let e2 = step(&s, &mut st, HOUR_MS, &Inputs::default(), &m, &mut n);
        assert_eq!(rents(&e2).len(), 1);
        let w = rents(&e2)[0].worker.clone();
        let r = st.rentable(&s, HOUR_MS, &w).unwrap();
        let got = st.rented(2 * HOUR_MS, r);
        assert_eq!((got.start_ms, got.end_ms), (2 * HOUR_MS, 8 * HOUR_MS));
        assert!(st.proposals.is_empty());
        assert!(matches!(st.log[0].outcome, Outcome::Rented(_)));
        assert!(st.spent_24h(2 * HOUR_MS) > 0);
        assert!(st.rentable(&s, 0, &w).unwrap_err().contains("no proposal"));
        // Running: no lane proposal until it is about to end.
        let e = step(&s, &mut st, 3 * HOUR_MS, &Inputs::default(), &m, &mut n);
        assert!(e.is_empty());
    }

    #[test]
    fn rentable_rechecks_caps_and_rig() {
        let s = Settings { lanes: 1, ..on() };
        let mut st = State::default();
        let e = step(&s, &mut st, 0, &Inputs::default(), &market(), &mut namer());
        let w = rents(&e)[0].worker.clone();
        let tight = Settings {
            max_sats_per_rental: 10,
            ..s.clone()
        };
        assert!(st
            .rentable(&tight, 0, &w)
            .unwrap_err()
            .contains("per-rental"));
        let day = Settings {
            max_sats_per_day: 10,
            ..s.clone()
        };
        assert!(st.rentable(&day, 0, &w).unwrap_err().contains("daily"));
        let mut same = rents(&e)[0].clone();
        same.worker = "other".into();
        st.rentals.push(Rental {
            end_ms: HOUR_MS,
            ..same
        });
        assert!(st
            .rentable(&s, 0, &w)
            .unwrap_err()
            .contains("already rented"));
        // A refusal is logged and drops the proposal.
        let r = rents(&e)[0].clone();
        st.failed(1, &r, "rig busy".into());
        assert!(st.proposals.is_empty());
        assert!(matches!(&st.log[0].outcome, Outcome::Failed { error, .. } if error == "rig busy"));
    }

    #[test]
    fn cost_has_fee_and_mrr_minimum() {
        let s = Settings::default();
        // 60 TH/s at 60 for 6 h = 900 sats + 3%.
        assert_eq!(rig(1, 60.0, 60.0).cost_sats(6.0, &s), 927);
        // Tiny rig: MRR charges at least 100 sats.
        assert_eq!(rig(1, 0.5, 50.0).cost_sats(3.0, &s), 103);
    }

    #[test]
    fn the_unspent_budget_is_for_sale_with_auto_purchase_on() {
        let s = Settings {
            auto: true,
            max_sats_per_day: 10_000,
            ..on()
        };
        // 100 TH/s at 50 for 6 h = 1,250 sats + 3% = 1,288 sats for 600
        // THh (≈ 1,918 PiH): about 671 msat/PiH. At 200 it is 2,685.
        let m = vec![
            rig(1, 100.0, 50.0),
            rig(2, 100.0, 50.0),
            rig(3, 100.0, 200.0),
        ];
        let mut st = State::default();
        let t0 = 1_000 * HOUR_MS;
        let inp = Inputs {
            sale_msat_per_pih: Some(900.0),
            ..Inputs::default()
        };
        step(&s, &mut st, t0, &inp, &m, &mut namer());
        let f = st.for_sale.clone().unwrap();
        // Only the two rigs under the sale price count.
        assert_eq!((f.rigs, f.cost_sats, f.sats_left), (2, 2 * 1_288, 10_000));
        let thh = 2.0 * 100.0 * 6.0;
        let tih = thh * 3_600e12 / TIH * (1.0 - PLAN_MARGIN);
        assert!((f.tih - tih).abs() < 1e-6, "{}", f.tih);
        assert!((st.for_sale_tih(&s, t0, HOUR_MS) - tih).abs() < 1e-6);
        // The TH/s they would bring online, at what each delivers.
        let ths = 2.0 * 100.0 * m[0].delivery(&s);
        assert!((f.delivered_ths - ths).abs() < 1e-9);
        assert!((st.for_sale_ths(&s, t0, HOUR_MS) - ths).abs() < 1e-9);
        // Auto purchase off: nothing rents by itself, so nothing counts.
        let off = Settings {
            auto: false,
            ..s.clone()
        };
        assert_eq!(st.for_sale_tih(&off, t0, HOUR_MS), 0.0);
        assert_eq!(st.for_sale_ths(&off, t0, HOUR_MS), 0.0);
        assert_eq!(State::default().for_sale_ths(&s, t0, HOUR_MS), 0.0);
        // Too old a pass counts nothing.
        assert_eq!(st.for_sale_tih(&s, t0 + 2 * HOUR_MS, HOUR_MS), 0.0);
        // A redemption rental made since takes its share off at once...
        let mut r = Rental {
            purpose: Purpose::Extra,
            rig_id: 1,
            ths: 100.0,
            delivery: 1.0,
            hours: 6.0,
            start_ms: t0,
            end_ms: t0 + 6 * HOUR_MS,
            cost_sats: 0,
            sats_per_th_day: 50.0,
            msat_per_pih: 671.0,
            above_sale_price: false,
            worker: "mrr-w9".into(),
            mrr_id: None,
            pool_id: None,
            profile_id: None,
        };
        r.cost_sats = 5_000;
        st.rented(t0, r);
        assert!((st.for_sale_tih(&s, t0, HOUR_MS) - tih / 2.0).abs() < 1e-6);
        // ... and the next pass leaves its rig out and plans on what is left.
        step(&s, &mut st, t0 + 60_000, &inp, &m, &mut namer());
        let f = st.for_sale.clone().unwrap();
        assert_eq!((f.sats_left, f.rigs), (5_000, 1));
        // A day on, the budget is back.
        step(&s, &mut st, t0 + DAY_MS, &inp, &m, &mut namer());
        assert_eq!(st.for_sale.clone().unwrap().sats_left, 10_000);
        // No sale price known: nothing is counted.
        step(
            &s,
            &mut st,
            t0 + DAY_MS,
            &Inputs::default(),
            &m,
            &mut namer(),
        );
        assert_eq!(st.for_sale, None);
        assert_eq!(st.for_sale_tih(&s, t0 + DAY_MS, HOUR_MS), 0.0);
    }

    #[test]
    fn for_sale_stops_at_the_budget_and_rig_count_and_skips_the_base_share() {
        let m: Vec<ListedRig> = (0..20).map(|i| rig(10 + i, 50.0, 50.0)).collect();
        // 50 TH/s for 6 h = 644 sats each.
        let sale = Inputs {
            sale_msat_per_pih: Some(900.0),
            ..Inputs::default()
        };
        let t0 = 1_000 * HOUR_MS;
        let by_budget = Settings {
            auto: true,
            max_sats_per_day: 2_000,
            ..on()
        };
        let mut st = State::default();
        step(&by_budget, &mut st, t0, &sale, &m, &mut namer());
        assert_eq!(st.for_sale.clone().unwrap().rigs, 3);
        let by_count = Settings {
            max_sats_per_day: 100_000,
            max_extra_rigs: 4,
            ..by_budget.clone()
        };
        let mut st = State::default();
        step(&by_count, &mut st, t0, &sale, &m, &mut namer());
        assert_eq!(st.for_sale.clone().unwrap().rigs, 4);
        // With base rigs, their renewals are held back first.
        let with_base = Settings {
            lanes: 2,
            max_sats_per_day: 20_000,
            ..by_budget.clone()
        };
        let mut st = State::default();
        step(&with_base, &mut st, t0, &sale, &m, &mut namer());
        let f = st.for_sale.clone().unwrap();
        assert!(f.reserve_sats > 0);
        assert_eq!(f.sats_left, 20_000 - f.reserve_sats);
        assert!(f.cost_sats <= f.sats_left);
        // Nothing left after the reserve: nothing for sale.
        let st = State {
            for_sale: Some(ForSale {
                sats_left: 0,
                tih: 5.0,
                at_ms: t0,
                ..ForSale::default()
            }),
            ..State::default()
        };
        assert_eq!(st.for_sale_tih(&by_budget, t0, HOUR_MS), 0.0);
    }

    #[test]
    fn no_history_rig_is_priced_at_assumed_delivery() {
        let s = Settings::default();
        let mut r = rig(1, 32.0, 80.0);
        r.rpi = None;
        assert_eq!(r.delivery(&s), 0.8);
        assert_eq!(r.effective_price(&s), 100.0);
        r.rpi = Some(20.0);
        assert_eq!(r.delivery(&s), 0.5);
    }

    #[test]
    fn msat_per_pih_matches_plan_numbers() {
        // 51.9 sats/TH/s/day + 3% ≈ 697 msat/PiH.
        let m = msat_per_pih(51.9 * 1.03);
        assert!((m - 696.6).abs() < 1.0, "{m}");
    }

    #[test]
    fn size_classes_double() {
        assert_eq!(size_class(0.2), 1.0);
        assert_eq!(size_class(3.0), 4.0);
        assert_eq!(size_class(8.0), 8.0);
        assert_eq!(size_class(9.0), 16.0);
    }

    #[test]
    fn lanes_start_staggered_and_hand_over() {
        let s = Settings {
            lanes: 3,
            max_sats_per_day: 18_000,
            ..on()
        };
        let mut st = State::default();
        // Rigs of the three base sizes, 16, 32 and 64 TH/s.
        let m: Vec<ListedRig> = (0..15)
            .map(|i| rig(400 + i, 16.0 * 2f64.powi((i % 3) as i32), 60.0))
            .collect();
        let mut n = namer();
        let t0 = 1_000 * HOUR_MS;
        let e = step(&s, &mut st, t0, &Inputs::default(), &m, &mut n);
        rent_all(&mut st, t0, &e);
        let r = rents(&e);
        assert_eq!(r.len(), 1, "only lane 0 at the start");
        assert_eq!(r[0].purpose, Purpose::Lane { lane: 0 });
        assert_eq!(r[0].ths, 16.0, "lane 0 is the smallest");
        assert_eq!(r[0].hours, 6.0);
        assert_eq!(st.lane_ths.len(), 3);
        // Lane 1 starts 2 h later, lane 2 after 4 h.
        let e = step(
            &s,
            &mut st,
            t0 + 2 * HOUR_MS,
            &Inputs::default(),
            &m,
            &mut n,
        );
        assert_eq!(rents(&e)[0].purpose, Purpose::Lane { lane: 1 });
        assert_eq!(rents(&e)[0].ths, st.lane_ths[1]);
        rent_all(&mut st, t0 + 2 * HOUR_MS, &e);
        let e = step(
            &s,
            &mut st,
            t0 + 4 * HOUR_MS,
            &Inputs::default(),
            &m,
            &mut n,
        );
        assert_eq!(rents(&e)[0].purpose, Purpose::Lane { lane: 2 });
        assert_eq!(rents(&e)[0].ths, 64.0);
        rent_all(&mut st, t0 + 4 * HOUR_MS, &e);
        // Nothing new mid-rental.
        let e = step(
            &s,
            &mut st,
            t0 + 5 * HOUR_MS,
            &Inputs::default(),
            &m,
            &mut n,
        );
        assert!(rents(&e).is_empty());
        // 5 min before lane 0 ends, its next rental is proposed.
        let e = step(
            &s,
            &mut st,
            t0 + 6 * HOUR_MS - 5 * 60_000,
            &Inputs::default(),
            &m,
            &mut n,
        );
        let r = rents(&e);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].purpose, Purpose::Lane { lane: 0 });
        rent_all(&mut st, t0 + 6 * HOUR_MS - 5 * 60_000, &e);
        // Every lane has its own rig and name.
        let ids: HashSet<u64> = st.rentals.iter().map(|r| r.rig_id).collect();
        let names: HashSet<&String> = st.rentals.iter().map(|r| &r.worker).collect();
        assert_eq!(ids.len(), 4);
        assert_eq!(names.len(), 4);
    }

    #[test]
    fn a_lane_that_ran_out_restarts_now() {
        let s = Settings { lanes: 1, ..on() };
        let mut st = State::default();
        let m = market();
        let mut n = namer();
        let e = step(&s, &mut st, 0, &Inputs::default(), &m, &mut n);
        rent_all(&mut st, 0, &e);
        let e = step(&s, &mut st, 7 * HOUR_MS, &Inputs::default(), &m, &mut n);
        assert_eq!(rents(&e)[0].start_ms, 7 * HOUR_MS);
    }

    #[test]
    fn backlog_check_rents_the_gap_in_doubling_sizes() {
        let s = Settings { lanes: 0, ..on() };
        let mut st = State::default();
        let mut m: Vec<ListedRig> = (0..20).map(|i| rig(200 + i, 16.0, 95.0)).collect();
        m.push(rig(300, 190.0, 51.9));
        // Enough work for ~100 TH/s over 6 h.
        let tih = 100e12 * 6.0 * 3600.0 / TIH;
        let inp = Inputs {
            backlog_tih: tih,
            live_ths: 4.0,
            sale_msat_per_pih: Some(848.0),
            ..Default::default()
        };
        let e = step(&s, &mut st, 0, &inp, &m, &mut namer());
        let r = rents(&e);
        assert_eq!(r.len(), 6, "{r:?}");
        let got: f64 = r.iter().map(|r| r.ths * r.delivery).sum();
        assert!(got + 4.0 >= 99.0, "{got}");
        // 96 TH/s over 10 rigs is 9.6 each → the 16 TH/s class, not the big rig.
        assert!(r.iter().all(|r| r.ths == 16.0), "{r:?}");
        assert!(r
            .iter()
            .all(|r| r.purpose == Purpose::Extra && r.hours == 6.0));
        // Small rigs at 95 cost more per hash than 848 msat/PiH.
        assert!(r.iter().all(|r| r.above_sale_price));
        let c = st.last_check.clone().unwrap();
        assert!((c.need_ths - 100.0).abs() < 0.01);
        assert_eq!(c.have_ths, 4.0);
        // Not again until 3 h later: the same proposals stay.
        let e2 = step(&s, &mut st, HOUR_MS, &inp, &m, &mut namer());
        assert_eq!(e2, e);
        // Rented: new rentals count until they are mining.
        rent_all(&mut st, HOUR_MS, &e);
        let e3 = step(&s, &mut st, HOUR_MS + 3 * HOUR_MS, &inp, &m, &mut namer());
        assert!(
            st.last_check.as_ref().unwrap().have_ths == 4.0,
            "15 min passed"
        );
        assert!(!rents(&e3).is_empty());
    }

    #[test]
    fn a_rented_extra_counts_in_the_last_check_at_once() {
        let s = Settings { lanes: 0, ..on() };
        let mut st = State::default();
        let inp = Inputs {
            backlog_tih: 100.0 * 1e12 * 6.0 * 3_600.0 / TIH,
            live_ths: 4.0,
            ..Default::default()
        };
        let e = step(&s, &mut st, 0, &inp, &market(), &mut namer());
        let gap = st.last_check.as_ref().unwrap().gap_ths;
        assert!(gap > 90.0, "{gap}");
        let r = rents(&e)[0].clone();
        let lane = Rental {
            purpose: Purpose::Lane { lane: 0 },
            ..r.clone()
        };
        let done = st.rented(HOUR_MS, r.clone());
        st.count_in_check(&s, &done);
        let c = st.last_check.clone().unwrap();
        let got = r.ths * r.delivery * (r.hours / s.finish_within_hours).min(1.0);
        assert!((c.have_ths - (4.0 + got)).abs() < 1e-9, "{c:?}");
        assert!((c.gap_ths - (gap - got)).abs() < 1e-9, "{c:?}");
        // Lane rentals were counted as proposals; one from before the
        // check is in its live hashrate.
        st.count_in_check(&s, &lane);
        let old = Rental {
            start_ms: 0,
            ..done.clone()
        };
        st.last_check.as_mut().unwrap().at_ms = 1;
        st.count_in_check(&s, &old);
        assert_eq!(st.last_check.as_ref().unwrap().have_ths, c.have_ths);
        // Filled: no gap and no budget hint left.
        st.last_check.as_mut().unwrap().budget_for_gap_sats = Some(u64::MAX / 2);
        st.last_check.as_mut().unwrap().need_ths = c.have_ths + 0.001;
        st.last_check.as_mut().unwrap().gap_ths = 0.001 + got;
        st.count_in_check(&s, &done);
        let c = st.last_check.unwrap();
        assert_eq!(c.gap_ths, 0.0);
        assert_eq!(c.budget_for_gap_sats, None);
        // No check yet: nothing to count.
        State::default().count_in_check(&s, &done);
    }

    #[test]
    fn a_partly_filled_gap_scales_the_budget_hint() {
        let s = on();
        let mut st = State {
            last_check: Some(Check {
                at_ms: 0,
                backlog_tih: 0.0,
                need_ths: 10.0,
                have_ths: 0.0,
                gap_ths: 10.0,
                budget_for_gap_sats: Some(s.max_sats_per_day * 4),
            }),
            ..Default::default()
        };
        let r = Rental {
            purpose: Purpose::Extra,
            ths: 5.0,
            delivery: 1.0,
            hours: s.finish_within_hours,
            start_ms: 0,
            end_ms: (s.finish_within_hours * HOUR_MS as f64) as u64,
            ..rents(&step(
                &s,
                &mut State::default(),
                0,
                &Inputs {
                    backlog_tih: 1e6,
                    ..Default::default()
                },
                &market(),
                &mut namer(),
            ))[0]
                .clone()
        };
        st.count_in_check(&s, &r);
        let c = st.last_check.unwrap();
        assert_eq!(c.gap_ths, 5.0);
        assert_eq!(c.budget_for_gap_sats, Some(s.max_sats_per_day * 2));
    }

    #[test]
    fn no_backlog_rents_no_extras() {
        let s = Settings { lanes: 0, ..on() };
        let mut st = State::default();
        let e = step(&s, &mut st, 0, &Inputs::default(), &market(), &mut namer());
        assert!(e.is_empty());
        assert_eq!(st.last_check.unwrap().gap_ths, 0.0);
    }

    #[test]
    fn redemption_rentals_lapse_and_spend_falls_back_to_the_base() {
        let s = Settings {
            lanes: 1,
            max_sats_per_day: 18_000,
            ..on()
        };
        let mut m: Vec<ListedRig> = (0..20).map(|i| rig(200 + i, 16.0, 60.0)).collect();
        m.push(rig(300, 100.0, 55.0));
        let mut st = State::default();
        let mut n = namer();
        let t0 = 1_000 * HOUR_MS;
        let busy = Inputs {
            backlog_tih: 200e12 * 6.0 * 3_600.0 / TIH,
            ..Inputs::default()
        };
        let e = step(&s, &mut st, t0, &busy, &m, &mut n);
        rent_all(&mut st, t0, &e);
        let extra = |st: &State, now| {
            st.running(now)
                .filter(|r| r.purpose == Purpose::Extra)
                .count()
        };
        assert!(extra(&st, t0) > 0, "{e:?}");
        // Work done: every pass after only renews the base lane.
        let mut now = t0;
        while now < t0 + 2 * DAY_MS {
            now += 30 * 60_000;
            let e = step(&s, &mut st, now, &Inputs::default(), &m, &mut n);
            assert!(
                rents(&e)
                    .iter()
                    .all(|r| r.purpose == Purpose::Lane { lane: 0 }),
                "{e:?}"
            );
            rent_all(&mut st, now, &e);
        }
        assert_eq!(extra(&st, now), 0, "extras ran out, not renewed");
        // A day on, only base rentals count against the budget.
        let base: u64 = st
            .rentals
            .iter()
            .filter(|r| r.start_ms + DAY_MS > now)
            .inspect(|r| assert_eq!(r.purpose, Purpose::Lane { lane: 0 }))
            .map(|r| r.cost_sats)
            .sum();
        assert_eq!(st.spent_24h(now), base);
        assert!(base as f64 <= s.max_sats_per_day as f64 * BASE_SHARE);
    }

    #[test]
    fn daily_cap_stops_and_says_so() {
        let s = Settings {
            lanes: 0,
            max_sats_per_day: 2_000,
            ..on()
        };
        let mut st = State::default();
        let tih = 400e12 * 6.0 * 3600.0 / TIH;
        let inp = Inputs {
            backlog_tih: tih,
            ..Inputs::default()
        };
        let e = step(&s, &mut st, 0, &inp, &market(), &mut namer());
        let planned: u64 = rents(&e).iter().map(|r| r.cost_sats).sum();
        assert!(planned <= 2_000);
        assert!(
            matches!(stops(&e).last(), Some(Stop::DailyCap { .. })),
            "{e:?}"
        );
    }

    #[test]
    fn rental_and_price_caps_stop_and_say_so() {
        // Half the budget keeps 5 rentals of 2,540 sats in a rolling day.
        let s = Settings {
            lanes: 1,
            max_sats_per_day: 26_000,
            ..on()
        };
        // Only a 190 TH/s rig for the lane: 6 h is 2,540 sats, under 3,000.
        let m = vec![rig(1, 190.0, 51.9)];
        let mut st = State::default();
        let e = step(&s, &mut st, 0, &Inputs::default(), &m, &mut namer());
        assert_eq!(rents(&e).len(), 1);
        // A tighter per-rental cap stops it.
        let s2 = Settings {
            max_sats_per_rental: 2_000,
            ..s.clone()
        };
        let mut st = State::default();
        let e = step(&s2, &mut st, 0, &Inputs::default(), &m, &mut namer());
        assert_eq!(
            stops(&e),
            vec![&Stop::RentalCap {
                cheapest_cost_sats: 2_540
            }]
        );
        // A lower price cap stops it too.
        let s3 = Settings {
            max_sats_per_th_day: 50.0,
            ..s
        };
        let mut st = State::default();
        let e = step(&s3, &mut st, 0, &Inputs::default(), &m, &mut namer());
        assert_eq!(
            stops(&e),
            vec![&Stop::PriceCap {
                cheapest_sats_per_th_day: 51.9
            }]
        );
    }

    #[test]
    fn no_fitting_rig_is_logged() {
        let s = Settings { lanes: 1, ..on() };
        let mut long = rig(1, 96.0, 50.0);
        long.min_hours = 12.0;
        let mut st = State::default();
        let e = step(&s, &mut st, 0, &Inputs::default(), &[long], &mut namer());
        assert_eq!(stops(&e), vec![&Stop::NoRig]);
    }

    #[test]
    fn extras_fall_back_to_any_size() {
        let s = Settings { lanes: 0, ..on() };
        let m = vec![rig(1, 190.0, 51.9)];
        let mut st = State::default();
        let inp = Inputs {
            backlog_tih: 2e12 * 6.0 * 3600.0 / TIH,
            ..Inputs::default()
        };
        let e = step(&s, &mut st, 0, &inp, &m, &mut namer());
        assert_eq!(rents(&e)[0].rig_id, 1);
        assert!(!rents(&e)[0].above_sale_price);
    }

    #[test]
    fn spend_and_rentals_roll_off_after_a_day() {
        let s = Settings { lanes: 1, ..on() };
        let mut st = State::default();
        let m = market();
        let mut n = namer();
        let e = step(&s, &mut st, 0, &Inputs::default(), &m, &mut n);
        rent_all(&mut st, 0, &e);
        assert!(st.spent_24h(1) > 0);
        assert_eq!(st.spent_24h(DAY_MS + 1), 0);
        step(&s, &mut st, 2 * DAY_MS, &Inputs::default(), &m, &mut n);
        assert!(st.rentals.is_empty());
        assert!(!st.log.is_empty());
    }

    #[test]
    fn log_is_capped() {
        let s = Settings { lanes: 1, ..on() };
        let mut st = State::default();
        let mut n = namer();
        let m = market();
        for i in 0..(LOG_KEEP as u64 + 20) {
            let e = step(&s, &mut st, i * 7 * HOUR_MS, &Inputs::default(), &m, &mut n);
            rent_all(&mut st, i * 7 * HOUR_MS, &e);
        }
        assert_eq!(st.log.len(), LOG_KEEP);
    }

    #[test]
    fn lane_sizes_double_and_add_up() {
        assert_eq!(lane_sizes(96.0, 2), vec![32.0, 64.0]);
        let three = lane_sizes(96.0, 3);
        assert!((three.iter().sum::<f64>() - 96.0).abs() < 1e-9);
        assert!((three[1] / three[0] - 2.0).abs() < 1e-9);
        assert!((three[2] / three[1] - 2.0).abs() < 1e-9);
        assert_eq!(lane_sizes(96.0, 1), vec![96.0]);
        assert!(lane_sizes(0.0, 3).is_empty());
        assert!(lane_sizes(96.0, 0).is_empty());
        // Neighbours' ranges meet: 32's top is 64's bottom.
        assert!((lane_range(32.0).1 - lane_range(64.0).0).abs() < 1e-9);
    }

    #[test]
    fn base_is_what_the_budget_buys() {
        let m: Vec<ListedRig> = (0..15)
            .map(|i| rig(400 + i, 16.0 * 2f64.powi((i % 3) as i32), 60.0))
            .collect();
        // 16 + 32 + 64 TH/s at 60 is 1,730 sats per 6 h; 5 a rolling day
        // is 8,650, half of an 18,000 budget.
        let s = Settings {
            lanes: 3,
            max_sats_per_day: 18_000,
            ..on()
        };
        let base = size_base(&s, &m);
        let sizes = lane_sizes(base, 3);
        for (size, want) in sizes.iter().zip([16.0, 32.0, 64.0]) {
            let (lo, hi) = lane_range(*size);
            assert!(lo < want && want <= hi, "{sizes:?}");
        }
        assert_eq!(base, base.floor(), "whole TH/s");
        // Too small a budget buys no base rigs of those sizes.
        let poor = Settings {
            max_sats_per_day: 100,
            ..on()
        };
        assert!(size_base(&poor, &m) < 16.0);
        // No lanes, no budget or no rigs: no base.
        assert_eq!(
            size_base(
                &Settings {
                    lanes: 0,
                    ..s.clone()
                },
                &m
            ),
            0.0
        );
        assert_eq!(
            size_base(
                &Settings {
                    max_sats_per_day: 0,
                    ..s.clone()
                },
                &m
            ),
            0.0
        );
        assert_eq!(size_base(&s, &[]), 0.0);
        // The base renews through a whole day without the daily cap.
        let mut st = State::default();
        let mut n = namer();
        let t0 = 1_000 * HOUR_MS;
        for k in 0..60 {
            let now = t0 + k * 30 * 60_000;
            let e = step(&s, &mut st, now, &Inputs::default(), &m, &mut n);
            assert!(stops(&e).is_empty(), "{k}: {e:?}");
            rent_all(&mut st, now, &e);
        }
    }

    #[test]
    fn base_rigs_are_the_best_value_the_budget_buys() {
        let s = Settings {
            lanes: 3,
            max_sats_per_day: 18_000,
            ..on()
        };
        // Small rigs cost more per hash than a big one, as on MRR.
        let m = vec![
            rig(1, 16.0, 70.0),
            rig(2, 32.0, 70.0),
            rig(3, 64.0, 70.0),
            rig(4, 150.0, 45.0),
        ];
        // 150 at 45 is 1,739 sats per 6 h, 6,956 a day; then 16 at 70,
        // 1,156 a day; 32 or 64 would pass half the budget, 9,000.
        assert_eq!(base_lanes(&s, &m), vec![16.0, 150.0]);
        let mut st = State::default();
        let e = step(&s, &mut st, 0, &Inputs::default(), &m, &mut namer());
        assert_eq!(st.base_ths, 166.0);
        assert_eq!(rents(&e)[0].ths, 16.0, "lane 0 is the smallest");
        // A rig too dear for the budget: the doubling sizes, so the lane
        // says which limit stops it.
        let poor = Settings {
            max_sats_per_day: 100,
            ..s.clone()
        };
        assert_eq!(base_lanes(&poor, &m).len(), 3);
        let e = step(
            &poor,
            &mut State::default(),
            0,
            &Inputs::default(),
            &m,
            &mut namer(),
        );
        assert!(!stops(&e).is_empty(), "{e:?}");
        assert!(base_lanes(
            &Settings {
                lanes: 0,
                ..s.clone()
            },
            &m
        )
        .is_empty());
        assert!(base_lanes(
            &Settings {
                max_sats_per_day: 0,
                ..s
            },
            &m
        )
        .is_empty());
    }

    #[test]
    fn base_rigs_pick_near_their_size_unless_much_cheaper() {
        let s = on();
        // 25.5 at 50 is cheaper, but 32 at 60 is the size wanted.
        let m = vec![rig(1, 25.5, 50.0), rig(2, 32.0, 60.0)];
        let cx = Ctx {
            s: &s,
            listing: &m,
            sale: None,
            used: HashSet::new(),
            spent: 0,
            reserve: 0,
        };
        assert_eq!(cx.pick_lane(32.0, 6.0).unwrap().0.id, 2);
        // Much cheaper and a bit off wins.
        let m = vec![rig(1, 23.0, 40.0), rig(2, 32.0, 60.0)];
        let cx = Ctx { listing: &m, ..cx };
        assert_eq!(cx.pick_lane(32.0, 6.0).unwrap().0.id, 1);
    }

    #[test]
    fn redemption_rentals_leave_room_for_the_base() {
        let s = Settings {
            lanes: 1,
            max_sats_per_day: 18_000,
            ..on()
        };
        let mut m: Vec<ListedRig> = (0..60).map(|i| rig(200 + i, 16.0, 60.0)).collect();
        m.extend((0..40).map(|i| rig(300 + i, 100.0, 55.0)));
        let mut st = State::default();
        let mut n = namer();
        let t0 = 1_000 * HOUR_MS;
        // Always far more waiting than the budget covers.
        let busy = Inputs {
            backlog_tih: 2_000e12 * 6.0 * 3_600.0 / TIH,
            ..Inputs::default()
        };
        let mut now = t0;
        while now < t0 + 3 * DAY_MS {
            let e = step(&s, &mut st, now, &busy, &m, &mut n);
            for x in &e {
                if let Outcome::Stopped { purpose, stop, .. } = &x.outcome {
                    assert_eq!(*purpose, Purpose::Extra, "base stopped: {stop:?}");
                }
            }
            rent_all(&mut st, now, &e);
            assert!(st.spent_24h(now) <= s.max_sats_per_day);
            now += 10 * 60_000;
        }
        assert!(st.rentals.iter().any(|r| r.purpose == Purpose::Extra));
    }

    #[test]
    fn a_gap_says_what_budget_covers_it() {
        let s = Settings {
            lanes: 0,
            max_sats_per_day: 1_000,
            ..on()
        };
        let m = vec![rig(1, 100.0, 100.0)];
        let mut st = State::default();
        // 100 TH/s for 6 h.
        let inp = Inputs {
            backlog_tih: 100e12 * 6.0 * 3_600.0 / TIH,
            ..Inputs::default()
        };
        let e = step(&s, &mut st, 0, &inp, &m, &mut namer());
        assert!(matches!(stops(&e)[..], [Stop::DailyCap { .. }]), "{e:?}");
        let c = st.last_check.clone().unwrap();
        assert!((c.gap_ths - 100.0).abs() < 1e-6);
        // 100 TH/s at 100 sats with the fee for 6 h is 2,575; twice that.
        assert_eq!(c.budget_for_gap_sats, Some(5_150));
        // No gap, no estimate.
        let e = step(
            &s,
            &mut st,
            10 * HOUR_MS,
            &Inputs::default(),
            &m,
            &mut namer(),
        );
        assert!(e.is_empty());
        assert_eq!(st.last_check.unwrap().budget_for_gap_sats, None);
    }

    #[test]
    fn json_shape() {
        let e = Entry {
            at_ms: 5,
            outcome: Outcome::Stopped {
                purpose: Purpose::Lane { lane: 2 },
                wanted_ths: 32.0,
                stop: Stop::DailyCap {
                    spent_sats: 1,
                    cost_sats: 2,
                },
            },
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["outcome"], "stopped");
        assert_eq!(v["kind"], "lane");
        assert_eq!(v["lane"], 2);
        assert_eq!(v["reason"], "daily_cap");
        let back: Entry = serde_json::from_value(v).unwrap();
        assert_eq!(back, e);
    }

    /// A stand-in for the router's replay: the rigs here at each moment
    /// fill the orders one after another, oldest first.
    fn fluid(orders: &[OpenOrder], rigs: &[PlanRig]) -> Vec<Option<f64>> {
        let mut edges: Vec<f64> = rigs
            .iter()
            .flat_map(|r| [r.from_s, r.until_s])
            .filter(|t| t.is_finite() && *t > 0.0)
            .collect();
        edges.push(f64::INFINITY);
        edges.sort_by(f64::total_cmp);
        let mut left: Vec<f64> = orders.iter().map(|o| o.remaining).collect();
        let mut out = vec![None; orders.len()];
        let mut t = 0.0;
        for next in edges {
            let rate: f64 = rigs
                .iter()
                .filter(|r| r.from_s <= t && r.until_s > t)
                .map(|r| r.rate)
                .sum();
            while let Some(k) = left.iter().position(|l| *l > 0.0) {
                if rate <= 0.0 {
                    break;
                }
                let need = left[k] / rate;
                if t + need > next {
                    left[k] -= rate * (next - t);
                    break;
                }
                t += need;
                left[k] = 0.0;
                out[k] = Some(t);
            }
            if left.iter().all(|l| *l <= 0.0) {
                break;
            }
            t = next;
        }
        out
    }

    const TH: f64 = 1e12;

    fn open(hashes: f64) -> OpenOrder {
        OpenOrder {
            size: hashes,
            remaining: hashes,
            routable: true,
            opened_ms: Some(0),
            ..Default::default()
        }
    }

    fn own(ths: f64) -> LiveRig {
        LiveRig {
            rate: ths * TH,
            on: None,
            user: Some("asherp.bitaxe".into()),
        }
    }

    fn replay_inputs(orders: Vec<OpenOrder>, rigs: Vec<LiveRig>) -> Inputs {
        Inputs {
            backlog_tih: orders.iter().map(|o| o.remaining / TIH).sum(),
            live_ths: rigs.iter().map(|r| r.rate / TH).sum(),
            sale_msat_per_pih: Some(848.0),
            orders,
            rigs,
            replay: Some(fluid),
        }
    }

    #[test]
    fn replay_rents_nothing_when_the_rigs_finish_in_time() {
        // 1 h of work on 10 TH/s: well inside 6 h.
        let inp = replay_inputs(vec![open(3600.0 * 10.0 * TH)], vec![own(10.0)]);
        let mut st = State::default();
        let e = step(&on(), &mut st, 0, &inp, &market(), &mut namer());
        assert!(rents(&e).is_empty(), "{e:?}");
    }

    #[test]
    fn replay_rents_one_cheap_big_rig_instead_of_many_small_ones() {
        // 150 TH/s for 6 h of work on 7 TH/s of own rigs. The backlog rule
        // splits it over 10 small rigs; the replay takes the 190 TH/s one.
        let work = 150.0 * TH * 6.0 * 3600.0;
        let inp = replay_inputs(vec![open(work)], vec![own(7.0)]);
        let mut st = State::default();
        let e = step(&on(), &mut st, 0, &inp, &market(), &mut namer());
        let r = rents(&e);
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].rig_id, 300);
        assert!(matches!(r[0].purpose, Purpose::Extra));
        // It really finishes in time with the margin.
        let rigs = vec![
            PlanRig {
                rate: 7.0 * TH,
                on: None,
                from_s: 0.0,
                until_s: f64::INFINITY,
            },
            PlanRig {
                rate: r[0].ths * r[0].delivery * TH,
                on: None,
                from_s: CONNECT_MS as f64 / 1e3,
                until_s: r[0].hours * 3600.0,
            },
        ];
        let f = fluid(&inp.orders, &rigs)[0].unwrap();
        assert!(f <= 6.0 * 3600.0 * (1.0 - PLAN_MARGIN), "{f}");
        // The old rule on the same backlog rents more rigs.
        let old = Inputs {
            replay: None,
            ..inp.clone()
        };
        let e = step(
            &on(),
            &mut State::default(),
            0,
            &old,
            &market(),
            &mut namer(),
        );
        assert!(rents(&e).len() > 1);
    }

    #[test]
    fn a_new_redemption_checks_at_once_not_on_schedule() {
        let s = on();
        let m = market();
        let mut st = State::default();
        // First check at 0 with nothing waiting; next one due at 3 h.
        step(
            &s,
            &mut st,
            0,
            &replay_inputs(vec![], vec![own(7.0)]),
            &m,
            &mut namer(),
        );
        assert_eq!(st.last_check.as_ref().unwrap().at_ms, 0);
        let work = 150.0 * TH * 6.0 * 3600.0;
        let mut o = open(work);
        o.opened_ms = Some(20 * 60_000);
        let inp = replay_inputs(vec![o.clone()], vec![own(7.0)]);
        // Unroutable, finished or undated orders don't count.
        for x in [
            OpenOrder {
                routable: false,
                ..o.clone()
            },
            OpenOrder {
                remaining: 0.0,
                ..o.clone()
            },
            OpenOrder {
                opened_ms: None,
                ..o.clone()
            },
        ] {
            assert!(!st.new_order(&replay_inputs(vec![x], vec![])));
        }
        assert!(st.new_order(&inp));
        let now = 21 * 60_000;
        let e = step(&s, &mut st, now, &inp, &m, &mut namer());
        assert!(!rents(&e).is_empty(), "{e:?}");
        assert_eq!(st.last_check.as_ref().unwrap().at_ms, now);
        // Seen now: the next pass keeps the proposals, no new check.
        assert!(!st.new_order(&inp));
        let again = step(&s, &mut st, now + 5 * 60_000, &inp, &m, &mut namer());
        assert_eq!(st.last_check.as_ref().unwrap().at_ms, now);
        assert_eq!(rents(&again), rents(&e));
        // No check yet: the first pass checks anyway.
        assert!(!State::default().new_order(&inp));
    }

    #[test]
    fn replay_keeps_within_the_daily_cap_and_does_its_best() {
        // Far more work than the budget can buy: it rents what helps,
        // under the caps, and no more than the budget.
        let work = 5_000.0 * TH * 6.0 * 3600.0;
        let inp = replay_inputs(vec![open(work)], vec![own(7.0)]);
        let s = Settings {
            max_sats_per_day: 4_000,
            ..on()
        };
        let e = step(&s, &mut State::default(), 0, &inp, &market(), &mut namer());
        let r = rents(&e);
        assert!(!r.is_empty());
        assert!(r.iter().map(|r| r.cost_sats).sum::<u64>() <= 4_000);
        assert!(r.iter().all(|r| r.cost_sats <= s.max_sats_per_rental));
        assert!(r.len() <= s.max_extra_rigs as usize);
    }

    #[test]
    fn replay_counts_rentals_not_mining_yet_and_ends_mining_ones() {
        let s = on();
        let m = market();
        let now = 10 * HOUR_MS;
        let work = 150.0 * TH * 5.0 * 3600.0;
        let mut o = open(work);
        o.opened_ms = Some(now);
        let big = |start_ms: u64, hours: f64| Rental {
            purpose: Purpose::Extra,
            rig_id: 300,
            ths: 190.0,
            delivery: 1.0,
            hours,
            start_ms,
            end_ms: start_ms + (hours * HOUR_MS as f64) as u64,
            cost_sats: 0,
            sats_per_th_day: 51.9,
            msat_per_pih: 0.0,
            above_sale_price: false,
            worker: "mrr-accio-lumos".into(),
            mrr_id: None,
            pool_id: None,
            profile_id: None,
        };
        let cx = |st: &State| Ctx {
            s: &s,
            listing: &m,
            sale: None,
            used: st.running(now).map(|r| r.rig_id).collect(),
            spent: 0,
            reserve: 0,
        };
        // Rented a minute ago, not mining yet: it arrives in the replay,
        // so nothing more is needed.
        let mut st = State::default();
        st.rentals.push(big(now - 60_000, 6.0));
        let inp = replay_inputs(vec![o.clone()], vec![own(7.0)]);
        assert!(replay_plan(&cx(&st), &st, now, &inp, fluid).is_empty());
        // Mining under its worker name but ending in 30 min: the rest
        // needs more rigs.
        let mut st = State::default();
        st.rentals.push(big(now - 330 * 60_000, 6.0));
        let rental_rig = LiveRig {
            rate: 190.0 * TH,
            on: Some(0),
            user: Some("asherp.mrr-accio-lumos".into()),
        };
        let inp = replay_inputs(vec![o.clone()], vec![own(7.0), rental_rig.clone()]);
        let more = replay_plan(&cx(&st), &st, now, &inp, fluid);
        assert!(!more.is_empty());
        assert!(more.iter().all(|(r, _, _)| r.id != 300));
        // A base rig (lane) under its name stays: renewed, not ended.
        let mut st = State::default();
        let mut lane = big(now - 330 * 60_000, 6.0);
        lane.purpose = Purpose::Lane { lane: 0 };
        st.rentals.push(lane);
        assert!(replay_plan(&cx(&st), &st, now, &inp, fluid).is_empty());
    }

    #[test]
    fn price_curve_prices_what_a_purchase_redeemed_now_would_rent() {
        let s = on();
        let m = market();
        let st = State::default();
        let inp = replay_inputs(vec![], vec![own(7.0)]);
        let c = price_curve(&s, &st, 0, &inp, &m).unwrap();
        assert_eq!(c.points.len(), PRICE_SIZES_PIH.len());
        assert_eq!(c.points[0].tih, 1_024.0);
        // 1 PiH: the own 7 TH/s finish it in minutes, so nothing to rent.
        assert_eq!(c.points[0].msat_per_pih, None);
        assert_eq!(c.points[0].rigs, 0);
        // 4,096 PiH needs rentals: priced at their cost per delivered hash,
        // fee included, so no cheaper than the cheapest rig with its fee.
        let big = c
            .points
            .iter()
            .find(|p| p.tih == 4_096.0 * 1_024.0)
            .unwrap();
        let price = big.msat_per_pih.unwrap();
        assert!(big.rigs > 0 && big.cost_sats > 0 && big.ths > 0.0);
        assert!(price >= msat_per_pih(s.with_fee(51.9)) * 0.999, "{price}");
        assert!(price <= msat_per_pih(s.with_fee(95.0)) * 1.01, "{price}");
        // Each size says when it would be filled with its rentals: 1 PiH on
        // the own rigs in minutes; 4,096 PiH within the plan's window,
        // far sooner than the own 7 TH/s alone (~7 days).
        let small = c.points[0].finish_s.unwrap();
        assert!(small > 0.0 && small < 3_600.0, "{small}");
        let done = big.finish_s.unwrap();
        let window = s.finish_within_hours * 3_600.0 * (1.0 - PLAN_MARGIN);
        assert!(done <= window, "{done} vs {window}");
        assert_eq!(c.finish_s(4_000.0 * 1_024.0), big.finish_s);
        assert_eq!(c.finish_s(1.0), c.points[0].finish_s);
        assert_eq!(c.finish_s(1e12), None);
        // The sale price plays no part.
        let cheap = Inputs {
            sale_msat_per_pih: Some(1.0),
            ..inp.clone()
        };
        assert_eq!(
            price_curve(&s, &st, 0, &cheap, &m).unwrap().points,
            c.points
        );
        // No replay, no curve.
        let blind = Inputs {
            replay: None,
            ..inp.clone()
        };
        assert!(price_curve(&s, &st, 0, &blind, &m).is_none());
    }

    #[test]
    fn price_surface_prices_each_size_and_finish_target() {
        let s = on();
        let m = market();
        let st = State::default();
        let inp = replay_inputs(vec![], vec![own(7.0)]);
        let p = price_surface(&s, &st, 0, &inp, &m, Some(650.0), None).unwrap();
        assert_eq!(p.sizes_pih, SURFACE_SIZES_PIH.to_vec());
        assert_eq!(p.hours, SURFACE_HOURS.to_vec());
        assert_eq!(p.connect_s, 0.0);
        assert_eq!(p.cells.len(), SURFACE_SIZES_PIH.len());
        let at = |pih: f64, h: f64| {
            let i = SURFACE_SIZES_PIH.iter().position(|x| *x == pih).unwrap();
            let j = SURFACE_HOURS.iter().position(|x| *x == h).unwrap();
            &p.cells[i][j]
        };
        // Rentals count as mining at once, so nothing is too soon: 16 PiH
        // in 1 min (~19 TH/s a PiH a minute) rents.
        assert!(p
            .cells
            .iter()
            .flatten()
            .all(|c| c.kind != CellKind::TooSoon));
        assert_eq!(at(16.0, 1.0 / 60.0).kind, CellKind::Rent);
        assert!(at(16.0, 1.0 / 60.0).finish_s.unwrap() <= 60.0);
        // Running rentals dearer than the hashprice price the rigs already
        // here: own cells and the own share of rented cells; leftover still
        // nets at the hashprice.
        let q = price_surface(&s, &st, 0, &inp, &m, Some(650.0), Some(800.0)).unwrap();
        assert_eq!(q.own_msat_per_pih, Some(800.0));
        // No rentals running: the listing's best value, if over hashprice.
        let best = best_value_msat_per_pih(&s, &m).unwrap();
        assert_eq!(p.own_msat_per_pih, Some(best.max(650.0)));
        for (a, b) in p.cells.iter().flatten().zip(q.cells.iter().flatten()) {
            assert_eq!(a.kind, b.kind);
            if a.kind == CellKind::Own {
                assert_eq!(b.sats_per_pih, Some(0.8));
            }
            if a.kind == CellKind::Rent {
                let pa = p.own_msat_per_pih.unwrap() / 1_000.0;
                let pih = (a.cost_sats as f64 + a.own_pih * pa) / a.sats_per_pih.unwrap();
                let want = (b.cost_sats as f64 + b.own_pih * 0.8) / pih;
                assert!((b.sats_per_pih.unwrap() - want).abs() < 1e-9);
                let net = want - b.leftover_pih * 0.65 / pih;
                assert!((b.net_sats_per_pih.unwrap() - net).abs() < 1e-9);
            }
        }
        let mut small = inp.clone();
        small.rigs = vec![own(100.0)];
        let p3 = price_surface(&s, &st, 0, &small, &m, None, None).unwrap();
        // 100 TH/s: ~80 PiH in 15 min, so 16..64 PiH are its own; ~5 PiH
        // in 1 min, so 1..4 PiH are then.
        let q = SURFACE_HOURS.iter().position(|h| *h == 0.25).unwrap();
        let row = |pih: f64| SURFACE_SIZES_PIH.iter().position(|x| *x == pih).unwrap();
        assert_eq!(p3.cells[row(16.0)][q].kind, CellKind::Own);
        assert!(p3.cells[row(16.0)][q].finish_s.unwrap() <= 900.0);
        assert_eq!(p3.cells[row(64.0)][q].kind, CellKind::Own);
        assert_eq!(p3.cells[row(128.0)][q].kind, CellKind::Rent);
        assert_eq!(p3.cells[row(4.0)][0].kind, CellKind::Own);
        assert_ne!(p3.cells[row(16.0)][0].kind, CellKind::Own);
        assert_eq!(p3.hours[0], 1.0 / 60.0);
        assert_eq!(p3.sizes_pih[0], 1.0);
        // 16 PiH in 24 h: the own 7 TH/s (~22 PiH an hour) are enough.
        assert_eq!(at(16.0, 24.0).kind, CellKind::Own);
        assert_eq!(at(16.0, 24.0).cost_sats, 0);
        // Priced at the rigs' own price, the net view too.
        let op = p.own_msat_per_pih.unwrap() / 1_000.0;
        assert_eq!(at(16.0, 24.0).sats_per_pih, Some(op));
        assert_eq!(at(16.0, 24.0).net_sats_per_pih, Some(op));
        assert_eq!(at(16.0, 24.0).own_pih, 16.0);
        // Rented cells: rent plus what's left for the own rigs at the
        // hashprice; rentals mine first, so only one of the two is > 0.
        for (row, pih) in p.cells.iter().zip(SURFACE_SIZES_PIH) {
            for c in row.iter().filter(|c| c.kind == CellKind::Rent) {
                let want = (c.cost_sats as f64 + c.own_pih * op) / pih;
                assert!((c.sats_per_pih.unwrap() - want).abs() < 1e-9);
                assert!(c.own_pih == 0.0 || c.leftover_pih == 0.0);
            }
        }
        // 256 PiH in 1 h needs rentals, done in time; priced per PiH
        // ordered, and less once leftover time mines at the hashprice.
        let c = at(256.0, 1.0);
        assert_eq!(c.kind, CellKind::Rent);
        assert!(c.rigs > 0 && c.cost_sats > 0);
        assert!(c.finish_s.unwrap() <= 3_600.0);
        let gross = c.sats_per_pih.unwrap();
        assert_eq!(c.own_pih, 0.0);
        assert!((gross - c.cost_sats as f64 / 256.0).abs() < 1e-9);
        assert!(c.leftover_pih > 0.0);
        let net = c.net_sats_per_pih.unwrap();
        assert!((gross - net - c.leftover_pih * 0.65 / 256.0).abs() < 1e-9);
        // Sooner costs more per PiH (MRR's 3 h minimum leaves more over).
        assert!(at(256.0, 0.5).sats_per_pih.unwrap() > at(256.0, 8.0).sats_per_pih.unwrap());
        // 4,096 PiH in 30 min doesn't fit the daily budget.
        assert_eq!(at(4_096.0, 0.5).kind, CellKind::Over);
        // Each size sells at its cheapest rental within Finish within.
        assert_eq!(p.finish_within_hours, Some(s.finish_within_hours));
        let r256 = SURFACE_SIZES_PIH.iter().position(|x| *x == 256.0).unwrap();
        let cheapest = p.cells[r256]
            .iter()
            .zip(&p.hours)
            .filter(|(c, h)| c.kind == CellKind::Rent && **h <= s.finish_within_hours)
            .filter_map(|(c, _)| c.sats_per_pih)
            .min_by(f64::total_cmp);
        assert!(cheapest.is_some());
        assert_eq!(p.row_sats_per_pih[r256], cheapest);
        // No hashprice: rented cells have no net; rigs here are priced at
        // the listing's best value.
        let p2 = price_surface(&s, &st, 0, &inp, &m, None, None).unwrap();
        assert!(p2
            .cells
            .iter()
            .flatten()
            .filter(|c| c.kind == CellKind::Rent)
            .all(|c| c.net_sats_per_pih.is_none()));
        assert_eq!(p2.own_msat_per_pih, best_value_msat_per_pih(&s, &m));
        assert_eq!(p2.hashprice_msat_per_pih, None);
        // No replay, no surface.
        let blind = Inputs {
            replay: None,
            ..inp.clone()
        };
        assert!(price_surface(&s, &st, 0, &blind, &m, None, None).is_none());
    }

    #[test]
    fn rigs_here_are_priced_at_running_rentals_never_under_hashprice() {
        assert_eq!(own_price(Some(650.0), Some(730.0)), Some(730.0));
        assert_eq!(own_price(Some(650.0), Some(500.0)), Some(650.0));
        assert_eq!(own_price(Some(650.0), None), Some(650.0));
        assert_eq!(own_price(None, Some(730.0)), Some(730.0));
        assert_eq!(own_price(None, None), None);
        // Best value: cheapest per delivered hash, fee in, under the caps.
        let s = on();
        let m = vec![
            rig(1, 16.0, 70.0),
            rig(2, 150.0, 45.0),
            rig(3, 200.0, 500.0),
        ];
        // 45 sats/TH/day + 3% over 86,400e12 / 2^50 PiH a TH/s-day.
        let want = 45.0 * 1.03 * 1_000.0 / (86_400e12 / PIH);
        let got = best_value_msat_per_pih(&s, &m).unwrap();
        assert!((got - want).abs() < 1.0, "{got} vs {want}");
        assert_eq!(best_value_msat_per_pih(&s, &[]), None);
    }

    #[test]
    fn a_later_target_keeps_a_cheaper_sooner_plan() {
        let cell = |kind: CellKind, v: Option<f64>, rigs: u32| SurfaceCell {
            kind,
            rigs,
            ths: 0.0,
            cost_sats: 0,
            leftover_pih: 0.0,
            own_pih: 0.0,
            sats_per_pih: v,
            net_sats_per_pih: v,
            finish_s: None,
        };
        let (own, rent, over) = (CellKind::Own, CellKind::Rent, CellKind::Over);
        let mut row = vec![
            cell(over, None, 0),
            cell(rent, Some(1.8), 1),
            cell(rent, Some(2.9), 2),
            cell(over, None, 0),
            cell(rent, Some(1.2), 1),
        ];
        carry_sooner_plans(&mut row);
        let got: Vec<_> = row
            .iter()
            .map(|c| (c.kind, c.sats_per_pih, c.rigs))
            .collect();
        assert_eq!(
            got,
            vec![
                (over, None, 0),
                (rent, Some(1.8), 1),
                (rent, Some(1.8), 1),
                (rent, Some(1.8), 1),
                (rent, Some(1.2), 1),
            ]
        );
        // Own rigs stay own; an own cell after a rental keeps its hashprice.
        let mut row = vec![
            cell(rent, Some(3.0), 1),
            cell(own, Some(0.65), 0),
            cell(over, None, 0),
        ];
        carry_sooner_plans(&mut row);
        assert_eq!(row[1].kind, own);
        assert_eq!((row[2].kind, row[2].sats_per_pih), (own, Some(0.65)));
    }

    #[test]
    fn a_size_sells_at_hashprice_if_own_rigs_fill_it_else_its_cheapest_rental() {
        let cell = |kind: CellKind, v: Option<f64>| SurfaceCell {
            kind,
            rigs: 0,
            ths: 0.0,
            cost_sats: 0,
            leftover_pih: 0.0,
            own_pih: 0.0,
            sats_per_pih: v,
            net_sats_per_pih: v,
            finish_s: None,
        };
        let (own, rent, soon, over) = (
            CellKind::Own,
            CellKind::Rent,
            CellKind::TooSoon,
            CellKind::Over,
        );
        let hours = [0.25, 4.0, 8.0];
        let cells = vec![
            // Own rigs only: the hashprice.
            vec![
                cell(soon, None),
                cell(own, Some(0.65)),
                cell(own, Some(0.65)),
            ],
            // Own rigs only past 6 h: its rental, 11, though a bigger size rents
            // for 0.9.
            vec![
                cell(soon, None),
                cell(rent, Some(11.0)),
                cell(own, Some(0.65)),
            ],
            // 0.7 at 8 h is past Finish within; 0.9 at 4 h counts.
            vec![
                cell(soon, None),
                cell(rent, Some(0.9)),
                cell(rent, Some(0.7)),
            ],
            // Nothing rentable in time.
            vec![cell(soon, None), cell(over, None), cell(rent, Some(0.5))],
        ];
        assert_eq!(
            row_prices(&cells, &hours, 6.0, Some(650.0)),
            vec![Some(0.65), Some(11.0), Some(0.9), None]
        );
        // With no cap the 8 h cells count: own rigs fill the second size.
        assert_eq!(
            row_prices(&cells, &hours, f64::INFINITY, Some(650.0)),
            vec![Some(0.65), Some(0.65), Some(0.7), Some(0.5)]
        );
        // No hashprice: own rigs alone set no price.
        assert_eq!(
            row_prices(&cells, &hours, 6.0, None),
            vec![None, Some(11.0), Some(0.9), None]
        );
        let p = PriceSurface {
            at_ms: 0,
            sizes_pih: vec![1.0, 16.0, 256.0, 4_096.0],
            hours: hours.to_vec(),
            row_sats_per_pih: row_prices(&cells, &hours, 6.0, Some(650.0)),
            cells,
            hashprice_msat_per_pih: Some(650.0),
            connect_s: 900.0,
            finish_within_hours: Some(6.0),
            own_msat_per_pih: Some(650.0),
        };
        // 2 PiH reads the 16 PiH row; past 4,096 PiH, nothing.
        assert_eq!(p.best_msat_per_pih(2.0 * 1_024.0), Some(11_000.0));
        assert_eq!(p.best_msat_per_pih(1_024.0), Some(650.0));
        assert_eq!(p.best_msat_per_pih(200.0 * 1_024.0), Some(900.0));
        assert_eq!(p.best_msat_per_pih(4_096.0 * 1_024.0), None);
        assert_eq!(p.best_msat_per_pih(8_192.0 * 1_024.0), None);
    }

    #[test]
    fn price_surface_shows_a_dash_past_the_limits_and_ignores_open_orders() {
        // A tiny daily budget: nothing big can be rented in time.
        let s = Settings {
            max_sats_per_day: 300,
            ..on()
        };
        let m = market();
        let inp = replay_inputs(vec![], vec![own(1.0)]);
        let p = price_surface(&s, &State::default(), 0, &inp, &m, None, None).unwrap();
        let last = p.cells.last().unwrap();
        let half = SURFACE_HOURS.iter().position(|h| *h == 0.5).unwrap();
        assert_eq!(last[half].kind, CellKind::Over);
        assert_eq!(last[half].sats_per_pih, None);
        // An open order already late calls for no rentals here: the cells
        // price only the new order, so a small order the own rigs finish
        // in time stays free even with it waiting.
        let late = OpenOrder {
            size: 10_000.0 * PIH,
            remaining: 10_000.0 * PIH,
            routable: true,
            opened_ms: Some(0),
            ..OpenOrder::default()
        };
        let inp = replay_inputs(vec![late], vec![own(7.0)]);
        let now = 48 * HOUR_MS;
        let p = price_surface(&on(), &State::default(), now, &inp, &m, None, None).unwrap();
        let r16 = SURFACE_SIZES_PIH.iter().position(|x| *x == 16.0).unwrap();
        let cell = &p.cells[r16][SURFACE_HOURS.len() - 1];
        // The planned price at a 24 h target also rents for the late order.
        let s24 = Settings {
            finish_within_hours: 24.0,
            ..on()
        };
        let curve = price_curve(&s24, &State::default(), now, &inp, &m).unwrap();
        let both = curve
            .points
            .iter()
            .find(|x| x.tih == 16.0 * 1_024.0)
            .unwrap();
        assert!(
            cell.cost_sats < both.cost_sats,
            "{} vs {}",
            cell.cost_sats,
            both.cost_sats
        );
    }

    #[test]
    fn price_curve_of_one_rig_is_its_price_with_the_fee() {
        let s = on();
        let m = vec![rig(1, 100.0, 60.0)];
        let inp = replay_inputs(vec![], vec![]);
        let c = price_curve(&s, &State::default(), 0, &inp, &m).unwrap();
        let p = c.points[8].msat_per_pih.unwrap();
        let want = msat_per_pih(s.with_fee(60.0));
        assert!((p / want - 1.0).abs() < 0.01, "{p} vs {want}");
        // Above the price cap: nothing to rent, no planned price.
        let capped = Settings {
            max_sats_per_th_day: 50.0,
            ..on()
        };
        let c = price_curve(&capped, &State::default(), 0, &inp, &m).unwrap();
        assert!(c.points.iter().all(|p| p.msat_per_pih.is_none()));
        // A rig already rented isn't offered again.
        let mut st = State::default();
        st.rentals.push(Rental {
            purpose: Purpose::Extra,
            rig_id: 1,
            ths: 100.0,
            delivery: 1.0,
            hours: 6.0,
            start_ms: 0,
            end_ms: 6 * HOUR_MS,
            cost_sats: 1_500,
            sats_per_th_day: 60.0,
            msat_per_pih: 0.0,
            above_sale_price: false,
            worker: "mrr-w1".into(),
            mrr_id: None,
            pool_id: None,
            profile_id: None,
        });
        let c = price_curve(&s, &st, HOUR_MS, &inp, &m).unwrap();
        assert_eq!(c.points[0].rigs, 0);
    }

    #[test]
    fn price_curve_reads_the_smallest_size_at_or_above() {
        let pt = |tih: f64, m: Option<f64>| PricePoint {
            tih,
            msat_per_pih: m,
            ..PricePoint::default()
        };
        let c = PriceCurve {
            at_ms: 0,
            points: vec![pt(1.0, None), pt(2.0, Some(800.0)), pt(4.0, Some(700.0))],
        };
        assert_eq!(c.at(0.5), None);
        assert_eq!(c.at(1.5), Some(800.0));
        assert_eq!(c.at(2.0), Some(800.0));
        assert_eq!(c.at(3.0), Some(700.0));
        assert_eq!(c.at(99.0), Some(700.0));
        assert_eq!(PriceCurve::default().at(1.0), None);
    }

    #[test]
    fn step_remembers_the_base_reserve() {
        let s = Settings { lanes: 3, ..on() };
        let mut st = State::default();
        step(&s, &mut st, 0, &Inputs::default(), &market(), &mut namer());
        assert!(st.reserve_sats > 0);
    }

    #[test]
    fn late_is_zero_in_time_and_grows_with_the_wait() {
        let o = vec![open(100.0), open(300.0)];
        assert_eq!(late(&o, &[Some(10.0), Some(20.0)], &[10.0, 20.0]), 0.0);
        let a = late(&o, &[Some(10.0), Some(3620.0)], &[10.0, 20.0]);
        let b = late(&o, &[Some(10.0), Some(7220.0)], &[10.0, 20.0]);
        assert!(a > 0.0 && b > a);
        assert!(late(&o, &[None, Some(0.0)], &[10.0, 20.0]) > b);
    }
}
