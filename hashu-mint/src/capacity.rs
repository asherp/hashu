//! How many `TiH` the mint can still sell.
//!
//! A Hashu mint's hashrate comes from rented machines (MiningRigRentals rigs
//! pointed at the proxy). Each rental delivers its hashrate until it ends, so
//! what the mint can still deliver is
//!
//! ```text
//! capacity_tih  = Σ rental TH/s × hours left × 3,274.2 TiH per THH
//! available_tih = capacity_tih − TiH already owed
//! ```
//!
//! where "owed" is ecash still in holders' hands, paid-but-unminted quotes
//! and the undelivered rest of open redemptions (the operator API's
//! obligations). A mint quote for more than `available_tih` is refused.
//!
//! Rentals come from the operator (control API / GUI) and, when an MRR API
//! key is configured, from the account's active MRR rentals. Both are kept
//! in `capacity.json` in the data dir so a restart keeps the limit.
//!
//! With Auto purchase on, what the unspent rental budget would rent now
//! counts like a rental's time left ([`CapacityBook::set_budget_source`],
//! [`crate::autorent::State::for_sale_tih`]), so what is for sale holds
//! as a rental runs out. Rentals made from it then count as rentals, and
//! their cost comes off the budget.
//!
//! With no rentals configured nothing can be sold: a mint must not take
//! payment for hashrate it has no machines to deliver. The operator can
//! turn the limit off explicitly (`limit: false`) to sell uncapped.
//!
//! The operator can also count the mint's own connected rigs (a Bitaxe at
//! home, say) by setting a live horizon. They back a stock of TiH, the same
//! rule supplier mints sell by ([`crate::stock`], #92): every hour it is
//! topped up to what the rigs produce within the horizon, and in between
//! it only goes down as buyers take it, so the quantity holds still while
//! the hashrate moves. To avoid counting rented rigs twice (they mine on the
//! proxy too), only measured hashrate above the running rentals' declared
//! TH/s is averaged:
//!
//! ```text
//! restock:  live batch = max(left, EWMA(max(0, measured − rented)) × horizon
//!                                  − owed the rentals do not cover)
//! headroom  = max(0, rentals' TiH left − (owed − sold from the live batch))
//!             + live batch left
//! ```
//!
//! The EWMA's half-life is horizon / 2. If the rigs go quiet the stock
//! still stands until it sells, so a mint that sold against it can end up
//! slow to deliver: the checkout ETA shows it.
//!
//! Rental `capacity_tih` is *declared* capacity (rentals × hours left), not the
//! hashrate the proxy measures right now. Headroom below
//! [`MIN_PURCHASE_TIH`] (2^10 TiH = 1 PiH ≈ 0.31 THH) cannot be sold: a 1 TH/s
//! rental with 15 minutes left is ≈ 820 TiH of capacity and nothing to sell.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use hashu_core::denom::tih_from_ths_hours;
use serde::{Deserialize, Serialize};

use crate::pricing::PricingError;
use crate::stock::{Stock, StockView};

/// Smallest purchase: 2^10 TiH = 1 PiH (≈ 0.31 THH), the same as the default
/// smallest redemption (`melt::DEFAULT_MIN_TIH`), since a smaller voucher
/// could not be redeemed on its own. At ~625 msat/PiH it is about 1 sat,
/// the smallest Lightning invoice the main mint issues. Headroom below it
/// is unsellable.
pub const MIN_PURCHASE_TIH: u64 = 1 << 10;

const MS_PER_HOUR: f64 = 3_600_000.0;

/// Shortest live horizon, the same floor supplier mints use.
pub const MIN_LIVE_HORIZON_HOURS: f64 = 1.0;

/// Measured hashrate (TH/s) of the rigs that fill this mint's orders.
pub type LiveHashrate = Arc<dyn Fn() -> f64 + Send + Sync>;

/// TiH the mine can sell against rentals its budget would make now
/// ([`crate::autorent::State::for_sale_tih`]); 0 when nothing rents by
/// itself.
pub type BudgetTih = Arc<dyn Fn() -> f64 + Send + Sync>;

struct LiveSource(LiveHashrate);

struct BudgetSource(BudgetTih);

impl std::fmt::Debug for BudgetSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BudgetSource")
    }
}

impl std::fmt::Debug for LiveSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LiveSource")
    }
}

/// One rented machine (or group of machines) mining on the proxy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rental {
    /// Free-form id: the MRR rental id, or one the operator chose.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    /// Hashrate in TH/s.
    pub ths: f64,
    /// When the rental stops mining, unix ms.
    pub end_ms: u64,
    /// What it cost per TH of work, sats, fees included: what the
    /// "rental cost + markup" price follows. `None`: unknown, or no cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sats_per_th: Option<f64>,
}

impl Rental {
    pub fn hours_left(&self, now_ms: u64) -> f64 {
        self.end_ms.saturating_sub(now_ms) as f64 / MS_PER_HOUR
    }
    /// TiH this rental can still deliver.
    pub fn tih_left(&self, now_ms: u64) -> f64 {
        tih_from_ths_hours(self.ths.max(0.0), self.hours_left(now_ms))
    }

    /// TiH this rental can still deliver within the next `window` hours
    /// (all of it with `None`).
    pub fn tih_within(&self, now_ms: u64, window: Option<f64>) -> f64 {
        let h = self.hours_left(now_ms);
        let h = window.map_or(h, |w| h.min(w.max(0.0)));
        tih_from_ths_hours(self.ths.max(0.0), h)
    }

    fn running(&self, now_ms: u64) -> bool {
        self.end_ms > now_ms
    }
}

/// What the rentals running at `now_ms` cost per TH of work, sats,
/// averaged by their TH/s. Rentals with no known cost (and the operator's
/// own rigs, which aren't rentals) don't count. `None` without any.
fn running_cost<'a>(rentals: impl Iterator<Item = &'a Rental>, now_ms: u64) -> Option<f64> {
    let (ths, cost) = rentals
        .filter(|r| r.running(now_ms) && r.ths > 0.0)
        .filter_map(|r| {
            r.sats_per_th
                .filter(|c| c.is_finite() && *c > 0.0)
                .map(|c| (r.ths, c))
        })
        .fold((0.0, 0.0), |(t, c), (ths, cost)| (t + ths, c + ths * cost));
    (ths > 0.0).then_some(cost / ths)
}

/// What the rentals running now cost per day.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RentalSpend {
    /// Sats per day of the running rentals with a known cost; `None`
    /// without any.
    pub sats_per_day: Option<f64>,
    /// TH/s of running rentals whose cost isn't known (not counted).
    pub ths_unknown_cost: f64,
}

fn rental_spend<'a>(rentals: impl Iterator<Item = &'a Rental>, now_ms: u64) -> RentalSpend {
    let mut out = RentalSpend::default();
    for r in rentals.filter(|r| r.running(now_ms) && r.ths > 0.0) {
        match r.sats_per_th.filter(|c| c.is_finite() && *c > 0.0) {
            // sats per TH of work × TH/s × seconds in a day.
            Some(c) => *out.sats_per_day.get_or_insert(0.0) += c * r.ths * 86_400.0,
            None => out.ths_unknown_cost += r.ths,
        }
    }
    out
}

/// TH/s of the rentals still running at `now_ms`.
fn running_ths<'a>(rentals: impl Iterator<Item = &'a Rental>, now_ms: u64) -> f64 {
    rentals
        .filter(|r| r.running(now_ms))
        .map(|r| r.ths.max(0.0))
        .sum()
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Persisted {
    /// `None` (auto): the limit is on, so without rentals nothing is sold.
    #[serde(default)]
    limit: Option<bool>,
    #[serde(default)]
    manual: Vec<Rental>,
    #[serde(default)]
    mrr: Vec<Rental>,
    #[serde(default)]
    mrr_synced_ms: Option<u64>,
    /// Count connected rigs' live hashrate × this many hours; `None` is off.
    #[serde(default)]
    live_horizon_hours: Option<f64>,
    /// The stock the live rigs back (#92).
    #[serde(default)]
    live_stock: Stock,
    /// Epoch the live stock was sized for, with epochs on (#126).
    #[serde(default)]
    stock_epoch: Option<u64>,
}

#[derive(Debug, Default)]
struct Inner {
    p: Persisted,
    mrr_enabled: bool,
    mrr_error: Option<String>,
    owed_tih: f64,
    owed_ms: Option<u64>,
    /// Running total the live stock is drawn down by; `None` until counted.
    sold_tih: Option<f64>,
    saved_ms: u64,
    /// With epochs on: the current epoch and the hours left in it.
    epoch: Option<(u64, f64)>,
    /// The ehash reserve's gap (#257) while it holds sales: TiH owed that
    /// neither the planned supply nor the reserve covers.
    reserve_gap: Option<f64>,
    /// Shared mine miners' part of owed and sold ([`CapacityBook::set_shared`]),
    /// left out of the mine's own.
    shared_owed: f64,
    shared_sold: f64,
}

/// Sales horizon with epochs on when the seller has set none: one epoch.
pub const EPOCH_DEFAULT_HORIZON_HOURS: f64 = hashu_core::epoch::EPOCH_HOURS;

impl Inner {
    /// `(hours a batch covers, half-life of the average)`, or `None` while
    /// live hashrate is not counted. With epochs on, live hashrate always
    /// counts and a batch covers the part of the current epoch inside the
    /// horizon: live issuance sells only the current epoch.
    fn live_sizing(&self) -> Option<(f64, f64)> {
        match self.epoch {
            Some((_, hours_left)) => {
                let h = self
                    .p
                    .live_horizon_hours
                    .unwrap_or(EPOCH_DEFAULT_HORIZON_HOURS);
                Some((hours_left.min(h).max(0.0), crate::stock::half_life_hours(h)))
            }
            None => self
                .p
                .live_horizon_hours
                .map(|h| (h, crate::stock::half_life_hours(h))),
        }
    }

    /// Hours ahead a rental's remaining hashrate may be sold. With epochs
    /// on, live issuance sells only the current epoch's part of the
    /// horizon, so a rental counts only that far: later epochs size their
    /// own share of it. Without epochs a rental sells all it has left.
    fn rental_window(&self) -> Option<f64> {
        self.epoch.and_then(|_| self.live_sizing().map(|(h, _)| h))
    }

    fn rentals(&self) -> impl Iterator<Item = &Rental> {
        self.p.manual.iter().chain(self.p.mrr.iter())
    }

    /// TiH the rentals can deliver within [`Self::rental_window`].
    fn rentals_tih(&self, now_ms: u64) -> f64 {
        let w = self.rental_window();
        self.rentals().map(|r| r.tih_within(now_ms, w)).sum()
    }
}

/// How often the hashrate average is written to disk between restocks.
const LIVE_SAVE_EVERY_MS: u64 = 60_000;

/// Rented capacity and what is already owed against it.
#[derive(Debug, Default)]
pub struct CapacityBook {
    inner: Mutex<Inner>,
    live: Mutex<Option<LiveSource>>,
    budget: Mutex<Option<BudgetSource>>,
    path: Option<PathBuf>,
}

/// What the GUI and checkout show.
#[derive(Debug, Clone, Serialize)]
pub struct CapacitySnapshot {
    /// Whether quotes beyond `available_tih` are refused.
    pub limit: bool,
    /// The operator set `limit` explicitly (otherwise it is on).
    pub limit_explicit: bool,
    pub rentals: Vec<RentalView>,
    /// TH/s of rentals still running.
    pub rented_ths: f64,
    /// Latest end among running rentals.
    pub ends_ms: Option<u64>,
    pub capacity_tih: f64,
    /// Of `capacity_tih`, what the rental budget would still rent now
    /// (0 unless Auto purchase is on).
    pub budget_tih: f64,
    pub owed_tih: f64,
    pub owed_updated_ms: Option<u64>,
    /// `capacity − owed`, negative when oversold.
    pub headroom_tih: f64,
    /// Whole TiH a buyer can still get; `None` while the limit is off.
    pub available_tih: Option<u64>,
    /// Capped, with some headroom but less than [`MIN_PURCHASE_TIH`]: the
    /// mint reads sold out only because TiH is sold in whole units.
    pub below_min: bool,
    pub mrr_enabled: bool,
    pub mrr_synced_ms: Option<u64>,
    pub mrr_error: Option<String>,
    /// The mint's own connected rigs (see the module docs).
    pub live: LiveView,
    /// Sales held by the ehash reserve (#257): the TiH gap it is mining
    /// into the reserve first. Nothing sells while set.
    pub reserve_gap_tih: Option<f64>,
}

/// Live hashrate × horizon, the part of capacity that is measured.
#[derive(Debug, Clone, Default, Serialize)]
pub struct LiveView {
    /// The proxy reports hashrate to this mint (false in tests or tools).
    pub available: bool,
    /// Counted in capacity: a horizon is set.
    pub on: bool,
    /// The seller's horizon: how far ahead they sell (with epochs on, the
    /// default when none is set). Later epochs it reaches sell separately.
    pub horizon_hours: Option<f64>,
    /// Hours the live batch covers: the horizon, or with epochs on the
    /// part of it inside the current epoch.
    pub batch_hours: Option<f64>,
    /// Measured TH/s of the rigs that fill this mint's orders.
    pub measured_ths: f64,
    /// Of that, TH/s already declared by running rentals.
    pub rented_ths: f64,
    /// `max(0, measured − rented)`: what the stock is sized from.
    pub extra_ths: f64,
    /// TiH this adds to capacity: what is left of the stock (0 while off).
    pub tih: f64,
    pub stock: StockView,
}

#[derive(Debug, Clone, Serialize)]
pub struct RentalView {
    pub source: &'static str,
    #[serde(flatten)]
    pub rental: Rental,
    pub hours_left: f64,
    /// TiH it can still deliver within the sales window (with epochs on,
    /// the current epoch's part of the horizon; otherwise until it ends).
    pub tih_left: f64,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

impl CapacityBook {
    /// In memory only, limit on: nothing to sell until a rental is set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Load `path` if it exists; changes are written back to it.
    pub fn load(path: PathBuf) -> anyhow::Result<Self> {
        let p = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| anyhow::anyhow!("parse {}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Persisted::default(),
            Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
        };
        Ok(Self {
            inner: Mutex::new(Inner {
                p,
                ..Default::default()
            }),
            live: Mutex::new(None),
            budget: Mutex::new(None),
            path: Some(path),
        })
    }

    fn save(&self, p: &Persisted) {
        let Some(path) = &self.path else { return };
        let tmp = path.with_extension("json.tmp");
        let r = serde_json::to_vec_pretty(p)
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(&tmp, b))
            .and_then(|_| std::fs::rename(&tmp, path));
        if let Err(e) = r {
            tracing::warn!(path = %path.display(), error = %e, "could not save capacity");
        }
    }

    /// Write the book now (on shutdown; the live stock's hashrate average
    /// is otherwise saved about once a minute).
    pub fn save_now(&self) {
        let g = self.inner.lock().unwrap();
        self.save(&g.p);
    }

    /// Replace the operator's time-limited hashrate (rentals).
    pub fn set_manual(&self, rentals: Vec<Rental>) {
        self.set_manual_at(rentals, now_ms())
    }

    /// [`Self::set_manual`] at `now_ms`.
    ///
    /// The operator lists hashrate that is (or is about to be) on the
    /// proxy and stops at a known time. The live average was built from
    /// everything measured, the listed rigs included, so the change in
    /// listed TH/s comes out of it at once and the stock starts a new batch
    /// sized from what is left: otherwise the average would take a
    /// half-life (up to a week with epochs) to forget the rented rigs, and
    /// the stock would keep selling them past their end.
    pub fn set_manual_at(&self, rentals: Vec<Rental>, now_ms: u64) {
        let budget = self.budget_tih();
        let mut g = self.inner.lock().unwrap();
        let before = running_ths(g.p.manual.iter(), now_ms);
        let after = running_ths(rentals.iter(), now_ms);
        g.p.manual = rentals;
        let delta = after - before;
        if delta != 0.0 {
            if let Some(avg) = g.p.live_stock.ewma.ths {
                g.p.live_stock.ewma.ths = Some((avg - delta).max(0.0));
                if let (Some((h, _)), Some(sold)) = (g.live_sizing(), g.sold_tih) {
                    let excess = self.owed_beyond_rentals(&g, now_ms, budget);
                    g.p.live_stock.resize(h, excess, sold, now_ms);
                    tracing::info!(
                        delta_ths = delta,
                        batch_tih = g.p.live_stock.batch_tih,
                        "time-limited hashrate changed; live stock resized"
                    );
                }
            }
        }
        g.saved_ms = now_ms;
        self.save(&g.p);
    }

    /// Turn the limit on or off, or back to automatic with `None`.
    pub fn set_limit(&self, limit: Option<bool>) {
        let mut g = self.inner.lock().unwrap();
        g.p.limit = limit;
        self.save(&g.p);
    }

    /// MRR sync is configured: the limit turns on even before the first sync.
    pub fn enable_mrr(&self) {
        self.inner.lock().unwrap().mrr_enabled = true;
    }

    /// MRR sync stopped or switched account: forget its rentals, so they
    /// stop counting. `enabled` says whether a new sync is starting.
    pub fn reset_mrr(&self, enabled: bool) {
        let mut g = self.inner.lock().unwrap();
        g.mrr_enabled = enabled;
        g.mrr_error = None;
        g.p.mrr.clear();
        g.p.mrr_synced_ms = None;
        self.save(&g.p);
    }

    /// Result of one MRR sync. On error the last good list is kept.
    pub fn set_mrr(&self, result: Result<Vec<Rental>, String>, now_ms: u64) {
        let mut g = self.inner.lock().unwrap();
        match result {
            Ok(rentals) => {
                g.p.mrr = rentals;
                g.p.mrr_synced_ms = Some(now_ms);
                g.mrr_error = None;
                self.save(&g.p);
            }
            Err(e) => g.mrr_error = Some(e),
        }
    }

    /// What the running rentals (manual and MRR) cost per TH of work,
    /// sats, averaged by TH/s; `None` when none has a known cost.
    pub fn rental_cost_sats_per_th(&self, now_ms: u64) -> Option<f64> {
        let g = self.inner.lock().unwrap();
        running_cost(g.p.manual.iter().chain(g.p.mrr.iter()), now_ms)
    }

    /// What the running rentals cost per day, sats, over those with a
    /// known cost, and the TH/s of running rentals whose cost is unknown.
    pub fn rental_spend(&self, now_ms: u64) -> RentalSpend {
        let g = self.inner.lock().unwrap();
        rental_spend(g.p.manual.iter().chain(g.p.mrr.iter()), now_ms)
    }

    /// Where live hashrate comes from (the proxy's operator rigs, TH/s).
    pub fn set_live_source(&self, f: LiveHashrate) {
        *self.live.lock().unwrap() = Some(LiveSource(f));
    }

    /// Count live hashrate × `hours`, or stop counting it with `None`.
    pub fn set_live_horizon(&self, hours: Option<f64>) -> Result<(), String> {
        if let Some(h) = hours {
            if !h.is_finite() || h < MIN_LIVE_HORIZON_HOURS {
                return Err(format!(
                    "live horizon must be at least {MIN_LIVE_HORIZON_HOURS} hour"
                ));
            }
        }
        let budget = self.budget_tih();
        let mut g = self.inner.lock().unwrap();
        let changed = g.p.live_horizon_hours != hours;
        g.p.live_horizon_hours = hours;
        // A new horizon starts a new batch sized for it, once there is
        // something to size it from; otherwise the next refresh stocks it.
        let size = g.live_sizing().map(|(h, _)| h);
        if let (true, Some(_), Some(h), Some(sold)) = (changed, hours, size, g.sold_tih) {
            if g.p.live_stock.ewma.ths.is_some() {
                let excess = self.owed_beyond_rentals(&g, now_ms(), budget);
                g.p.live_stock.resize(h, excess, sold, now_ms());
            }
        }
        self.save(&g.p);
        Ok(())
    }

    /// Running total of TiH sold (and reserved by open quotes), from the
    /// mint's quotes; the live stock is drawn down by it.
    pub fn set_sold(&self, sold_tih: f64) {
        let mut g = self.inner.lock().unwrap();
        g.sold_tih = Some((sold_tih - g.shared_sold).max(0.0));
    }

    /// What shared mine miners sold from their own offers (`sold_tih`,
    /// including held quotes) and still owe (`owed_tih`). The mint's
    /// quotes count those sales too; they come off what
    /// [`Self::set_owed`] and [`Self::set_sold`] are given from then on,
    /// since the miners' hashrate, not the mine's, backs them.
    pub fn set_shared(&self, owed_tih: f64, sold_tih: f64) {
        let mut g = self.inner.lock().unwrap();
        g.shared_owed = owed_tih.max(0.0);
        g.shared_sold = sold_tih.max(0.0);
    }

    /// Owed TiH the running rentals and the rental budget cannot cover.
    fn owed_beyond_rentals(&self, g: &Inner, now_ms: u64, budget_tih: f64) -> f64 {
        (g.owed_tih - g.rentals_tih(now_ms) - budget_tih).max(0.0)
    }

    /// Count what the rental budget would still rent in what is for sale.
    pub fn set_budget_source(&self, f: BudgetTih) {
        *self.budget.lock().unwrap() = Some(BudgetSource(f));
    }

    fn budget_tih(&self) -> f64 {
        self.budget
            .lock()
            .unwrap()
            .as_ref()
            .map(|BudgetSource(f)| f())
            .filter(|t| t.is_finite())
            .unwrap_or(0.0)
            .max(0.0)
    }

    /// Sample the live rigs into the hashrate average and restock the live
    /// stock if a horizon has passed. Call after [`Self::set_owed`] and
    /// [`Self::set_sold`].
    pub fn refresh_live(&self, now_ms: u64) {
        let measured = self.live.lock().unwrap().as_ref().map(|LiveSource(f)| f());
        let budget = self.budget_tih();
        let mut g = self.inner.lock().unwrap();
        let (Some((h, half_life)), Some(measured), Some(sold)) =
            (g.live_sizing(), measured, g.sold_tih)
        else {
            return;
        };
        let rented = running_ths(g.rentals(), now_ms);
        let extra = (if measured.is_finite() { measured } else { 0.0 } - rented).max(0.0);
        let excess = self.owed_beyond_rentals(&g, now_ms, budget);
        // A new epoch starts a new batch sized for it.
        let mut restocked = false;
        if let Some((epoch, _)) = g.epoch {
            if g.p.stock_epoch != Some(epoch) {
                if g.p.live_stock.ewma.ths.is_some() {
                    g.p.live_stock.resize(h, excess, sold, now_ms);
                    restocked = true;
                }
                g.p.stock_epoch = Some(epoch);
            }
        }
        restocked |=
            g.p.live_stock
                .tick_sized(Some(extra), half_life, h, excess, sold, now_ms, false);
        if restocked {
            tracing::info!(batch_tih = g.p.live_stock.batch_tih, "live stock restocked");
        }
        if restocked || now_ms.saturating_sub(g.saved_ms) >= LIVE_SAVE_EVERY_MS {
            g.saved_ms = now_ms;
            self.save(&g.p);
        }
    }

    /// Restock the live stock now (the operator asked).
    pub fn restock_live(&self, now_ms: u64) -> Result<(), String> {
        let budget = self.budget_tih();
        let mut g = self.inner.lock().unwrap();
        let Some((h, half_life)) = g.live_sizing() else {
            return Err("set a live horizon first".into());
        };
        let Some(sold) = g.sold_tih else {
            return Err("still counting what the mint owes; try again in a few seconds".into());
        };
        let excess = self.owed_beyond_rentals(&g, now_ms, budget);
        g.p.live_stock
            .tick_sized(None, half_life, h, excess, sold, now_ms, true);
        g.saved_ms = now_ms;
        self.save(&g.p);
        Ok(())
    }

    /// With epochs on (#126): the current epoch and the hours left in it.
    /// The live stock then covers only what is left of that epoch, and a
    /// new epoch starts a new batch.
    pub fn set_epoch(&self, epoch: u64, hours_left: f64) {
        self.inner.lock().unwrap().epoch = Some((epoch, hours_left));
    }

    /// The seller's live horizon, if set.
    pub fn live_horizon_hours(&self) -> Option<f64> {
        self.inner.lock().unwrap().p.live_horizon_hours
    }

    /// The current epoch and hours left in it, with epochs on.
    pub fn epoch(&self) -> Option<(u64, f64)> {
        self.inner.lock().unwrap().epoch
    }

    /// Hold every sale while the ehash reserve has a gap (#257): `Some`
    /// with the gap holds, `None` sells as usual.
    pub fn set_reserve_hold(&self, gap_tih: Option<f64>) {
        self.inner.lock().unwrap().reserve_gap = gap_tih.filter(|g| *g > 0.0);
    }

    /// TiH already owed (from the mint's obligations).
    pub fn set_owed(&self, owed_tih: f64, now_ms: u64) {
        let mut g = self.inner.lock().unwrap();
        g.owed_tih = (owed_tih - g.shared_owed).max(0.0);
        g.owed_ms = Some(now_ms);
    }

    pub fn snapshot(&self, now_ms: u64) -> CapacitySnapshot {
        // Read the proxy before taking our own lock.
        let measured = self.live.lock().unwrap().as_ref().map(|LiveSource(f)| f());
        let budget_tih = self.budget_tih();
        let g = self.inner.lock().unwrap();
        // Auto means on: no rented hashrate, nothing to sell.
        let limit = g.p.limit.unwrap_or(true);
        let window = g.rental_window();
        let rentals: Vec<RentalView> =
            g.p.manual
                .iter()
                .map(|r| ("manual", r))
                .chain(g.p.mrr.iter().map(|r| ("mrr", r)))
                .map(|(source, r)| RentalView {
                    source,
                    rental: r.clone(),
                    hours_left: r.hours_left(now_ms),
                    tih_left: r.tih_within(now_ms, window),
                })
                .collect();
        let running = rentals.iter().filter(|r| r.rental.end_ms > now_ms);
        // An empty sum is -0.0, which the GUI would print as "-0.00".
        let rented_ths = running
            .clone()
            .map(|r| r.rental.ths.max(0.0))
            .sum::<f64>()
            .max(0.0);
        let ends_ms = running.map(|r| r.rental.end_ms).max();
        let sold = g.sold_tih.unwrap_or(0.0);
        let sizing = g.live_sizing();
        let mut live = live_view(measured, rented_ths, sizing.map(|(h, _)| h));
        // Report the horizon as set, not as cut to the epoch's end: the
        // dashboard fills its horizon box from this, and saving that box
        // back would shrink the horizon and stop later epochs' sales.
        live.batch_hours = live.horizon_hours;
        if live.horizon_hours.is_some() && g.epoch.is_some() {
            live.horizon_hours = Some(
                g.p.live_horizon_hours
                    .unwrap_or(EPOCH_DEFAULT_HORIZON_HOURS),
            );
        }
        // What the budget would rent sells like a rental's time left.
        let rentals_tih: f64 = rentals.iter().map(|r| r.tih_left).sum::<f64>() + budget_tih;
        let headroom_tih = if live.on {
            let (h, half_life) = sizing.unwrap_or((0.0, 0.0));
            live.stock = g.p.live_stock.view(h, sold);
            live.stock.half_life_hours = half_life;
            live.tih = if g.sold_tih.is_some() {
                live.stock.left_tih
            } else {
                0.0
            };
            // Sales from the live batch are already taken out of it; the
            // rest of what is owed falls on the rentals.
            let owed_rest = (g.owed_tih - live.stock.sold_tih).max(0.0);
            (rentals_tih - owed_rest).max(0.0) + live.tih
        } else {
            rentals_tih - g.owed_tih
        };
        let capacity_tih = rentals_tih + live.tih;
        CapacitySnapshot {
            limit,
            limit_explicit: g.p.limit.is_some(),
            rentals,
            rented_ths,
            ends_ms,
            capacity_tih,
            budget_tih,
            owed_tih: g.owed_tih,
            owed_updated_ms: g.owed_ms,
            headroom_tih,
            available_tih: if g.reserve_gap.is_some() {
                Some(0)
            } else {
                limit.then(|| {
                    let a = headroom_tih.max(0.0).floor() as u64;
                    if a < MIN_PURCHASE_TIH {
                        0
                    } else {
                        a
                    }
                })
            },
            below_min: limit && headroom_tih > 0.0 && headroom_tih < MIN_PURCHASE_TIH as f64,
            mrr_enabled: g.mrr_enabled,
            mrr_synced_ms: g.p.mrr_synced_ms,
            mrr_error: g.mrr_error.clone(),
            live,
            reserve_gap_tih: g.reserve_gap,
        }
    }

    /// Refuse a quote for more TiH than the rentals can still deliver.
    pub fn check(&self, amount_tih: u64, now_ms: u64) -> Result<(), PricingError> {
        match self.snapshot(now_ms).available_tih {
            Some(available) if amount_tih > available => Err(PricingError::SoldOut {
                requested: amount_tih,
                available,
            }),
            _ => Ok(()),
        }
    }
}

fn live_view(measured_ths: Option<f64>, rented_ths: f64, horizon: Option<f64>) -> LiveView {
    let measured = measured_ths
        .filter(|t| t.is_finite())
        .unwrap_or(0.0)
        .max(0.0);
    let extra = (measured - rented_ths).max(0.0);
    let on = horizon.is_some() && measured_ths.is_some();
    LiveView {
        available: measured_ths.is_some(),
        on,
        horizon_hours: horizon,
        batch_hours: horizon,
        measured_ths: measured,
        rented_ths: rented_ths.min(measured),
        extra_ths: extra,
        // Filled from the stock by the snapshot.
        tih: 0.0,
        stock: StockView::default(),
    }
}

/// Parse an operator rental: `{ "ths", "end_ms" }` or `{ "ths", "hours" }`
/// (from now), with optional `id` and `label`.
pub fn rental_from_json(v: &serde_json::Value, now_ms: u64) -> Result<Rental, String> {
    let ths = v
        .get("ths")
        .and_then(|x| x.as_f64())
        .filter(|x| x.is_finite() && *x >= 0.0)
        .ok_or("each rental needs ths, a non-negative number of TH/s")?;
    let end_ms = match (v.get("end_ms").and_then(|x| x.as_u64()), v.get("hours")) {
        (Some(end), _) => end,
        (None, Some(h)) => {
            let h = h
                .as_f64()
                .filter(|h| h.is_finite() && *h >= 0.0 && *h < 24.0 * 366.0)
                .ok_or("hours must be a non-negative number")?;
            now_ms + (h * MS_PER_HOUR) as u64
        }
        (None, None) => return Err("each rental needs end_ms or hours".into()),
    };
    let s = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    Ok(Rental {
        id: s("id"),
        label: s("label"),
        ths,
        end_ms,
        sats_per_th: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: u64 = 3_600_000;
    /// TiH in one TH/s for an hour.
    const T: f64 = hashu_core::denom::TIH_PER_THH;

    #[test]
    fn small_accessors() {
        let r = Rental {
            id: "r".into(),
            label: String::new(),
            ths: 1.0,
            end_ms: 2 * H,
            sats_per_th: None,
        };
        assert!((r.tih_left(H) - T).abs() < 1e-6);
        let book = CapacityBook::new();
        assert_eq!(book.epoch(), None);
        book.set_epoch(7, 12.0);
        assert_eq!(book.epoch(), Some((7, 12.0)));
        book.set_live_source(Arc::new(|| 1.0));
        assert!(format!("{:?}", LiveSource(Arc::new(|| 1.0))).contains("LiveSource"));
    }

    fn rental(ths: f64, end_ms: u64) -> Rental {
        Rental {
            id: String::new(),
            label: String::new(),
            ths,
            end_ms,
            sats_per_th: None,
        }
    }

    #[test]
    fn rental_cost_is_averaged_by_ths_over_running_rentals() {
        let book = CapacityBook::new();
        assert_eq!(book.rental_cost_sats_per_th(0), None);
        let cost = |ths, end_ms, c| Rental {
            sats_per_th: c,
            ..rental(ths, end_ms)
        };
        // 1 TH/s at 4 and 3 TH/s at 8 average to 7; the unknown cost, the
        // ended rental and the zero-hashrate one don't count.
        book.set_manual(vec![cost(1.0, 10 * H, Some(4.0)), cost(5.0, 10 * H, None)]);
        book.set_mrr(
            Ok(vec![
                cost(3.0, 10 * H, Some(8.0)),
                cost(9.0, H, Some(100.0)),
                cost(0.0, 10 * H, Some(100.0)),
                cost(2.0, 10 * H, Some(f64::NAN)),
            ]),
            2 * H,
        );
        assert_eq!(book.rental_cost_sats_per_th(2 * H), Some(7.0));
        // Per day: (1×4 + 3×8) sats/TH × 86,400 s; 5 + 2 TH/s unknown.
        assert_eq!(
            book.rental_spend(2 * H),
            RentalSpend {
                sats_per_day: Some(28.0 * 86_400.0),
                ths_unknown_cost: 7.0,
            }
        );
        assert_eq!(book.rental_spend(11 * H), RentalSpend::default());
        // All ended: none.
        assert_eq!(book.rental_cost_sats_per_th(11 * H), None);
        // The cost round-trips through the saved file; none is left out.
        let v = serde_json::to_value(cost(1.0, 1, Some(2.5))).unwrap();
        assert_eq!(v["sats_per_th"], 2.5);
        assert!(serde_json::to_value(rental(1.0, 1))
            .unwrap()
            .get("sats_per_th")
            .is_none());
        let back: Rental = serde_json::from_value(v).unwrap();
        assert_eq!(back.sats_per_th, Some(2.5));
    }

    #[test]
    fn a_reserve_gap_holds_every_sale() {
        let b = CapacityBook::new();
        b.set_limit(Some(false));
        assert!(b.check(1_000_000, 0).is_ok());
        b.set_reserve_hold(Some(500.0));
        let s = b.snapshot(0);
        assert_eq!(s.available_tih, Some(0));
        assert_eq!(s.reserve_gap_tih, Some(500.0));
        assert!(b.check(1, 0).is_err());
        // No gap (or none above zero) sells again.
        b.set_reserve_hold(Some(0.0));
        assert!(b.check(1_000_000, 0).is_ok());
        b.set_reserve_hold(None);
        assert_eq!(b.snapshot(0).reserve_gap_tih, None);
    }

    #[test]
    fn headroom_under_one_tih_is_below_min() {
        // A 1 TH/s rental with 15 minutes left: 0.25 THH ≈ 819 TiH
        // declared, under the 1,024 TiH minimum: 0 to sell.
        let b = CapacityBook::new();
        b.set_manual(vec![rental(1.0, 900_000)]);
        let s = b.snapshot(0);
        assert!((s.headroom_tih - 0.25 * T).abs() < 1e-6);
        assert_eq!(s.available_tih, Some(0));
        assert!(s.below_min);
        // Nothing rented, or the minimum or more, is not "below the minimum".
        assert!(!CapacityBook::new().snapshot(0).below_min);
        b.set_manual(vec![rental(1.0, 2 * H)]);
        assert!(!b.snapshot(0).below_min);
        // Uncapped never reads sold out.
        b.set_manual(vec![rental(1.0, 3_344_400)]);
        b.set_limit(Some(false));
        assert!(!b.snapshot(0).below_min);
    }

    #[test]
    fn no_rentals_means_nothing_to_sell() {
        let b = CapacityBook::new();
        let s = b.snapshot(0);
        assert!(s.limit);
        assert_eq!(s.available_tih, Some(0));
        assert_eq!(
            b.check(1, 0),
            Err(PricingError::SoldOut {
                requested: 1,
                available: 0
            })
        );
        // Only an explicit "off" sells without rentals.
        b.set_limit(Some(false));
        assert_eq!(b.snapshot(0).available_tih, None);
        assert!(b.check(1_000_000, 0).is_ok());
    }

    #[test]
    fn shared_mine_sales_come_off_the_mines_own() {
        let b = CapacityBook::new();
        b.set_shared(30.0, 50.0);
        b.set_owed(100.0, 0);
        b.set_sold(120.0);
        let g = b.inner.lock().unwrap();
        assert_eq!(g.owed_tih, 70.0);
        assert_eq!(g.sold_tih, Some(70.0));
        drop(g);
        // Never below nothing.
        b.set_shared(500.0, 500.0);
        b.set_owed(100.0, 0);
        b.set_sold(100.0);
        let g = b.inner.lock().unwrap();
        assert_eq!((g.owed_tih, g.sold_tih), (0.0, Some(0.0)));
    }

    #[test]
    fn capacity_is_hashrate_times_time_left_minus_owed() {
        let b = CapacityBook::new();
        // 100 TH/s for 3 h, 50 TH/s for 1 h, one already over.
        b.set_manual(vec![
            rental(100.0, 3 * H),
            rental(50.0, H),
            rental(999.0, 0),
        ]);
        // 350 THH ≈ 1,145,963 TiH; 120 THH owed.
        b.set_owed(120.0 * T, 0);
        let s = b.snapshot(0);
        assert!(s.limit);
        assert_eq!(s.rented_ths, 150.0);
        assert_eq!(s.ends_ms, Some(3 * H));
        assert!((s.capacity_tih - 350.0 * T).abs() < 1e-6);
        let avail = (230.0 * T).floor() as u64;
        assert_eq!(s.available_tih, Some(avail));
        assert!(b.check(avail, 0).is_ok());
        assert_eq!(
            b.check(avail + 1, 0),
            Err(PricingError::SoldOut {
                requested: avail + 1,
                available: avail
            })
        );
        // An hour later: 200 THH left, 120 owed.
        assert_eq!(b.snapshot(H).available_tih, Some((80.0 * T).floor() as u64));
        // After every rental ends nothing can be sold.
        assert_eq!(b.snapshot(4 * H).available_tih, Some(0));
        assert!(b.check(1, 4 * H).is_err());
    }

    #[test]
    fn the_rental_budget_sells_like_time_left() {
        let b = CapacityBook::new();
        // Nothing rented, nothing of the budget counted: nothing to sell.
        assert_eq!(b.snapshot(0).available_tih, Some(0));
        let budget = Arc::new(Mutex::new(50.0 * T));
        let src = budget.clone();
        b.set_budget_source(Arc::new(move || *src.lock().unwrap()));
        b.set_manual(vec![rental(10.0, H)]);
        b.set_owed(20.0 * T, 0);
        let s = b.snapshot(0);
        assert!((s.budget_tih - 50.0 * T).abs() < 1e-6);
        assert!((s.capacity_tih - 60.0 * T).abs() < 1e-6);
        assert_eq!(s.available_tih, Some((40.0 * T).floor() as u64));
        // As the rental runs out the budget part holds.
        let s = b.snapshot(H);
        assert_eq!(s.available_tih, Some((30.0 * T).floor() as u64));
        // A budget source that reports nonsense counts nothing.
        *budget.lock().unwrap() = f64::NAN;
        assert_eq!(b.snapshot(0).budget_tih, 0.0);
        *budget.lock().unwrap() = -5.0;
        assert_eq!(b.snapshot(0).budget_tih, 0.0);
    }

    #[test]
    fn the_rental_budget_covers_owed_before_the_live_stock() {
        let b = CapacityBook::new();
        b.set_live_source(Arc::new(|| 10.0));
        b.set_live_horizon(Some(2.0)).unwrap();
        b.set_owed(30.0 * T, 0);
        b.set_sold(0.0);
        b.set_budget_source(Arc::new(|| 100.0 * T));
        b.refresh_live(0);
        let s = b.snapshot(0);
        // The rigs' 20 THh stay for sale: the budget covers the 30 owed.
        assert!((s.live.tih - 20.0 * T).abs() < 1.0, "{}", s.live.tih);
        assert!(
            (s.headroom_tih - 90.0 * T).abs() < 1.0,
            "{}",
            s.headroom_tih
        );
        b.restock_live(0).unwrap();
        assert!((b.snapshot(0).live.tih - 20.0 * T).abs() < 1.0);
    }

    #[test]
    fn oversold_shows_negative_headroom() {
        let b = CapacityBook::new();
        b.set_manual(vec![rental(10.0, H)]);
        b.set_owed(25.0 * T, 0);
        let s = b.snapshot(0);
        assert!((s.headroom_tih + 15.0 * T).abs() < 1e-6);
        assert_eq!(s.available_tih, Some(0));
    }

    #[test]
    fn explicit_limit_overrides_auto() {
        let b = CapacityBook::new();
        b.set_manual(vec![rental(10.0, H)]);
        b.set_limit(Some(false));
        assert!(b.check(100_000, 0).is_ok());
        b.set_limit(None);
        assert!(b.check(100_000, 0).is_err());
        // MRR configured but not yet synced: limit on, nothing to sell.
        let m = CapacityBook::new();
        m.enable_mrr();
        assert_eq!(m.snapshot(0).available_tih, Some(0));
    }

    #[test]
    fn mrr_error_keeps_last_list() {
        let b = CapacityBook::new();
        b.set_mrr(Ok(vec![rental(40.0, 2 * H)]), 0);
        b.set_mrr(Err("Bad Nonce".into()), 1);
        let s = b.snapshot(0);
        assert_eq!(s.rented_ths, 40.0);
        assert_eq!(s.mrr_error.as_deref(), Some("Bad Nonce"));
        assert_eq!(s.mrr_synced_ms, Some(0));
    }

    #[test]
    fn reset_mrr_drops_its_rentals() {
        let b = CapacityBook::new();
        b.enable_mrr();
        b.set_mrr(Ok(vec![rental(40.0, 2 * H)]), 0);
        b.reset_mrr(false);
        let s = b.snapshot(0);
        assert!(!s.mrr_enabled);
        assert_eq!(s.rented_ths, 0.0);
        assert_eq!(s.mrr_synced_ms, None);
    }

    #[test]
    fn persists_across_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capacity.json");
        let b = CapacityBook::load(path.clone()).unwrap();
        b.set_manual(vec![rental(12.5, 5 * H)]);
        b.set_limit(Some(true));
        let again = CapacityBook::load(path).unwrap();
        let s = again.snapshot(0);
        assert!(s.limit_explicit);
        assert!((s.capacity_tih - 62.5 * T).abs() < 1e-6);
    }

    #[test]
    fn live_rigs_back_a_stock_that_holds_still() {
        let b = CapacityBook::new();
        let ths = Arc::new(Mutex::new(1.2));
        let t = ths.clone();
        b.set_live_source(Arc::new(move || *t.lock().unwrap()));
        // Measured, but off until the operator sets a horizon.
        b.set_sold(0.0);
        b.refresh_live(0);
        let s = b.snapshot(0);
        assert!(s.live.available && !s.live.on);
        assert_eq!(s.available_tih, Some(0));
        b.set_live_horizon(Some(24.0)).unwrap();
        b.refresh_live(0);
        let s = b.snapshot(0);
        assert!((s.live.tih - 28.8 * T).abs() < 1e-6);
        assert_eq!(s.available_tih, Some((28.8 * T).floor() as u64));
        // A buyer takes 10 THH: owed and sold both rise, counted once.
        b.set_owed(10.0 * T, H);
        b.set_sold(10.0 * T);
        b.refresh_live(H);
        assert_eq!(b.snapshot(H).available_tih, Some((18.8 * T).floor() as u64));
        // The rig goes quiet and the redemption fills: same stock on sale.
        *ths.lock().unwrap() = 0.0;
        let m = H + H / 2;
        b.set_owed(0.0, m);
        b.refresh_live(m);
        assert_eq!(b.snapshot(m).available_tih, Some((18.8 * T).floor() as u64));
        // Off again.
        b.set_live_horizon(None).unwrap();
        assert!(!b.snapshot(0).live.on);
        assert_eq!(b.snapshot(0).available_tih, Some(0));
    }

    #[test]
    fn live_does_not_count_rented_rigs_twice() {
        let b = CapacityBook::new();
        // 10 TH/s rented for 2 h; the proxy measures 11 TH/s in all.
        b.set_manual(vec![rental(10.0, 2 * H)]);
        b.set_live_source(Arc::new(|| 11.0));
        b.set_live_horizon(Some(5.0)).unwrap();
        b.set_sold(0.0);
        b.refresh_live(0);
        let s = b.snapshot(0);
        assert!((s.live.extra_ths - 1.0).abs() < 1e-9);
        assert!((s.capacity_tih - 25.0 * T).abs() < 1e-6);
        // Owed within what the rentals cover falls on them, not the stock.
        b.set_owed(15.0 * T, 0);
        let s = b.snapshot(0);
        assert!((s.headroom_tih - 10.0 * T).abs() < 1e-6);
        // Measuring less than rented: the stock already listed stays.
        b.set_live_source(Arc::new(|| 7.0));
        b.refresh_live(H);
        let s = b.snapshot(0);
        assert_eq!(s.live.extra_ths, 0.0);
        assert!((s.live.tih - 5.0 * T).abs() < 1e-6);
    }

    #[test]
    fn live_stock_persists_and_restocks_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capacity.json");
        let b = CapacityBook::load(path.clone()).unwrap();
        b.set_live_source(Arc::new(|| 1.0));
        b.set_live_horizon(Some(10.0)).unwrap();
        assert!(b.restock_live(0).is_err());
        b.set_sold(0.0);
        b.refresh_live(0);
        b.set_sold(5_000.0);
        let left = b.snapshot(0).live.tih;
        let again = CapacityBook::load(path).unwrap();
        again.set_live_source(Arc::new(|| 1.0));
        again.set_sold(5_000.0);
        again.refresh_live(H / 2);
        assert!((again.snapshot(H / 2).live.tih - left).abs() < 1e-6);
        again.restock_live(H).unwrap();
        assert!((again.snapshot(H).live.tih - 10.0 * T).abs() < 1e-3);
    }

    #[test]
    fn live_horizon_validated_and_persisted() {
        let b = CapacityBook::new();
        assert!(b.set_live_horizon(Some(0.5)).is_err());
        assert!(b.set_live_horizon(Some(f64::NAN)).is_err());
        // Without a proxy the horizon is kept but nothing is counted.
        b.set_live_horizon(Some(3.0)).unwrap();
        let s = b.snapshot(0);
        assert!(!s.live.available && !s.live.on && s.live.tih == 0.0);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capacity.json");
        CapacityBook::load(path.clone())
            .unwrap()
            .set_live_horizon(Some(12.0))
            .unwrap();
        let again = CapacityBook::load(path).unwrap();
        assert_eq!(again.snapshot(0).live.horizon_hours, Some(12.0));
    }

    #[test]
    fn parses_hours_or_end() {
        let r = rental_from_json(
            &serde_json::json!({"ths": 40, "hours": 2.5, "label": "bitaxe"}),
            1_000,
        )
        .unwrap();
        assert_eq!(r.end_ms, 1_000 + 9_000_000);
        assert_eq!(r.label, "bitaxe");
        let r = rental_from_json(&serde_json::json!({"ths": 1.5, "end_ms": 77}), 0).unwrap();
        assert_eq!(r.end_ms, 77);
        assert!(rental_from_json(&serde_json::json!({"ths": -1, "hours": 1}), 0).is_err());
        assert!(rental_from_json(&serde_json::json!({"ths": 1}), 0).is_err());
    }
}

#[cfg(test)]
mod epoch_tests {
    use super::*;
    use std::sync::Arc;

    const H: u64 = 3_600_000;
    const T: f64 = hashu_core::denom::TIH_PER_THH;

    fn rental(ths: f64, end_ms: u64) -> Rental {
        Rental {
            id: String::new(),
            label: String::new(),
            ths,
            end_ms,
            sats_per_th: None,
        }
    }

    #[test]
    fn epochs_size_the_live_stock_to_the_epoch() {
        let b = CapacityBook::new();
        b.set_live_source(Arc::new(|| 1.0));
        b.set_owed(0.0, 0);
        b.set_sold(0.0);
        // No horizon set, but epochs on: live hashrate counts.
        b.set_epoch(10, 100.0);
        b.refresh_live(0);
        let s = b.snapshot(0);
        assert!(s.live.on);
        let want = tih_from_ths_hours(1.0, 100.0);
        assert!(
            (s.live.stock.batch_tih - want).abs() < 1e-6,
            "{:?}",
            s.live.stock
        );
        // Hourly top-ups never shrink the stock as the epoch runs down...
        b.set_epoch(10, 50.0);
        b.refresh_live(2 * 3_600_000);
        assert!((b.snapshot(0).live.stock.batch_tih - want).abs() < 1e-6);
        // ...but a new epoch starts a new batch for its whole length.
        b.set_epoch(11, 336.0);
        b.refresh_live(3 * 3_600_000);
        let s = b.snapshot(3 * 3_600_000);
        assert!((s.live.stock.batch_tih - tih_from_ths_hours(1.0, 336.0)).abs() < 1e-6);
    }

    #[test]
    fn adding_time_limited_hashrate_takes_it_out_of_the_stock_now() {
        let b = CapacityBook::new();
        // 10 TH/s on the proxy, 24 h horizon: the stock sells all 10.
        b.set_live_source(Arc::new(|| 10.0));
        b.set_live_horizon(Some(24.0)).unwrap();
        b.set_owed(0.0, 0);
        b.set_sold(0.0);
        b.refresh_live(0);
        let full = b.snapshot(0).available_tih.unwrap() as f64;
        assert!((full - 240.0 * T).abs() < 1.0);
        // 8 of those TH/s are rented and stop in 6 h.
        b.set_manual_at(vec![rental(8.0, 6 * H)], 0);
        let s = b.snapshot(0);
        assert!((s.live.stock.ewma_ths - 2.0).abs() < 1e-9);
        // 2 TH/s × 24 h from the stock plus 8 TH/s × 6 h from the rental.
        let want = 48.0 * T + 48.0 * T;
        assert!((s.headroom_tih - want).abs() < 1e-6, "{}", s.headroom_tih);
        // The average no longer drifts back up from the rented rigs.
        b.refresh_live(H);
        assert!((b.snapshot(H).live.stock.ewma_ths - 2.0).abs() < 1e-9);
        // Taking the entry away again puts its TH/s back into the average.
        b.set_manual_at(vec![], H);
        assert!((b.snapshot(H).live.stock.ewma_ths - 10.0).abs() < 1e-9);
    }

    #[test]
    fn with_epochs_a_rental_sells_only_the_current_epochs_window() {
        let b = CapacityBook::new();
        b.set_live_source(Arc::new(|| 0.0));
        b.set_owed(0.0, 0);
        b.set_sold(0.0);
        // 30 h left in the epoch, 24 h horizon; the rental runs 72 h.
        b.set_epoch(10, 30.0);
        b.set_live_horizon(Some(24.0)).unwrap();
        b.set_manual_at(vec![rental(5.0, 72 * H)], 0);
        let s = b.snapshot(0);
        assert!((s.capacity_tih - 5.0 * 24.0 * T).abs() < 1e-6);
        assert!((s.rentals[0].tih_left - 5.0 * 24.0 * T).abs() < 1e-6);
        // A rental ending sooner counts until it ends.
        b.set_manual_at(vec![rental(5.0, 3 * H)], 0);
        assert!((b.snapshot(0).capacity_tih - 15.0 * T).abs() < 1e-6);
    }

    #[test]
    fn the_horizon_reads_back_as_set_past_the_epochs_end() {
        let b = CapacityBook::new();
        b.set_live_source(Arc::new(|| 1.0));
        b.set_owed(0.0, 0);
        b.set_sold(0.0);
        b.set_epoch(10, 32.0);
        b.set_live_horizon(Some(48.0)).unwrap();
        b.refresh_live(0);
        let s = b.snapshot(0);
        // The setting reads back as 48 h, so saving it again keeps it...
        assert_eq!(s.live.horizon_hours, Some(48.0));
        // ...while the live batch covers only this epoch's 32 h.
        assert_eq!(s.live.batch_hours, Some(32.0));
        let want = tih_from_ths_hours(1.0, 32.0);
        assert!((s.live.stock.batch_tih - want).abs() < 1e-6);
    }
}
