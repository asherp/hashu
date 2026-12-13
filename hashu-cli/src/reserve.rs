//! The ehash reserve: keep the mine solvent in hashes (#257).
//!
//! The rule ([`hashu_mint::reserve`]):
//!
//! ```text
//! owed TiH <= planned supply TiH + TiH covered by held reserve ehash
//! ```
//!
//! With the reserve on (operator setting, off by default), every
//! [`TICK`] the mine counts the rule's terms ([`refresh`]). While there is
//! a gap:
//!
//! - **Nothing new sells.** The live stock and swap room read 0 (the
//!   capacity book's hold) and future epochs refuse purchases, until the
//!   rule holds again.
//! - **The mine mines the gap into the reserve.** When no expired epoch is
//!   being mined, the designated pool ([`crate::expired`]) opens the mine's
//!   own redemption for the gap into the expired-epoch pool, under the
//!   same key, and files what the pool pays into the reserve. It stops
//!   once the gap closes, or when an expired epoch needs the pool.
//!
//! The reserve belongs to holders. When an epoch ends, its pot is seeded
//! from the reserve before anything is mined for it, so claims open at
//! epoch end as they always have. The operator never converts it: it is
//! kept apart from the ehash the mine takes in swaps at other pools,
//! which is the operator's own. Swaps at a reserve pool go into the
//! reserve, since that ehash backs the TiH just issued for it.
//!
//! Only ehash held at reserve pools (the expired-epoch pool and its
//! backups) counts toward coverage, at full work value whether the pool
//! has paid the day out or not.
//!
//! Coverage can be published at `GET /v1/hashu/reserve` (an operator
//! setting, off by default: answers 404 while off): owed and the reserve
//! are measured; planned supply is the operator's plan, a forecast.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;
use hashu_mint::capacity::{now_ms, CapacityBook};
use hashu_mint::epoch::Epochs;
use hashu_mint::expired_pot::Pots;
use hashu_mint::hashpool;
use hashu_mint::reserve::{coverage, Coverage, Holding};
use serde::Serialize;
use serde_json::{json, Value};

/// How often the rule is checked.
pub const TICK: Duration = Duration::from_secs(60);

/// How long a pool's mint has to say its days' share scale and stage.
const POOL_TIMEOUT: Duration = Duration::from_secs(5);

/// What the planned supply is, said wherever it is shown.
pub const PLAN_NOTE: &str =
    "The operator's own plan for its hashrate over the horizon: a forecast, not measured work.";

/// The rule as last counted.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    /// The reserve is on: a gap holds sales and is mined into the reserve.
    pub on: bool,
    /// Sales are held now.
    pub selling_held: bool,
    #[serde(flatten)]
    pub coverage: Coverage,
    /// Of what is owed, sealed epochs' work still waiting its turn.
    pub queued_expired_tih: u64,
    /// The pools whose ehash counts (expired-epoch pool, then backups).
    pub pools: Vec<String>,
    /// Ehash held at reserve pools.
    pub holdings: Vec<Holding>,
    /// Ehash the reserve holds at pools no longer on the list: still the
    /// holders', but it counts for nothing.
    pub elsewhere: Vec<Holding>,
    /// TiH the reserve's own redemptions were opened for, in all.
    pub mined_tih: u64,
    /// TiH of work moved into each ended epoch's pot.
    pub seeded: BTreeMap<u64, u64>,
    pub epoch: u64,
    pub horizon_hours: f64,
    pub updated_ms: u64,
}

static LAST: RwLock<Option<Status>> = RwLock::new(None);

/// How often a point is kept for the chart.
pub const HISTORY_EVERY_MS: u64 = 10 * 60 * 1000;

/// Most points kept: a week at [`HISTORY_EVERY_MS`].
pub const HISTORY_MAX: usize = 7 * 24 * 6;

/// One counted point of the rule, for the solvency chart: all in TiH.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, serde::Deserialize)]
pub struct Point {
    pub t_ms: u64,
    pub owed: f64,
    /// The operator's planned supply (a forecast).
    pub supply: f64,
    /// What the reserve counts for.
    pub reserve: f64,
    pub gap: f64,
    /// The reserve was on.
    pub on: bool,
}

/// The rule as counted over time, kept in `reserve-history.json`.
#[derive(Debug, Default)]
pub struct History {
    path: Option<std::path::PathBuf>,
    points: std::sync::Mutex<std::collections::VecDeque<Point>>,
}

impl History {
    /// Kept at `path` (read now if it exists; a damaged file starts over),
    /// or in memory with `None`.
    pub fn open(path: Option<std::path::PathBuf>) -> Self {
        let points = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            path,
            points: std::sync::Mutex::new(points),
        }
    }

    /// Keep `s` if the last point is [`HISTORY_EVERY_MS`] old.
    pub fn record(&self, s: &Status) -> bool {
        let mut g = self.points.lock().unwrap();
        if g.back()
            .is_some_and(|p| s.updated_ms < p.t_ms + HISTORY_EVERY_MS)
        {
            return false;
        }
        g.push_back(Point {
            t_ms: s.updated_ms,
            owed: s.coverage.owed_tih,
            supply: s.coverage.planned_supply_tih,
            reserve: s.coverage.reserve_tih,
            gap: s.coverage.gap_tih,
            on: s.on,
        });
        while g.len() > HISTORY_MAX {
            g.pop_front();
        }
        if let Some(path) = &self.path {
            let tmp = path.with_extension("json.tmp");
            let r = serde_json::to_vec(&*g)
                .map_err(std::io::Error::other)
                .and_then(|b| std::fs::write(&tmp, b))
                .and_then(|_| std::fs::rename(&tmp, path));
            if let Err(e) = r {
                tracing::warn!(path = %path.display(), error = %e, "could not save the reserve's history");
            }
        }
        true
    }

    pub fn points(&self) -> Vec<Point> {
        self.points.lock().unwrap().iter().copied().collect()
    }
}

static HISTORY: std::sync::OnceLock<History> = std::sync::OnceLock::new();

/// Keep the rule's history in `data_dir` (the operator's mine, once).
pub fn keep_history(data_dir: &std::path::Path) {
    let _ = HISTORY.set(History::open(Some(data_dir.join("reserve-history.json"))));
}

/// The rule as last counted on the operator's mine.
pub fn last() -> Option<Status> {
    LAST.read().unwrap().clone()
}

fn store(s: Option<Status>) {
    *LAST.write().unwrap() = s;
}

/// TiH to mine into the reserve now: the gap, while the reserve is on and
/// has one.
pub fn wanted_tih() -> Option<u64> {
    let s = last()?;
    (s.on && s.selling_held).then(|| s.coverage.gap_tih.ceil() as u64)
}

/// The reserve's ehash by pool, valued from each pool's published days
/// (share scale and stage), or the last rate the mine read when the pool
/// doesn't answer.
pub async fn holdings(pots: &Pots, main_mint: Option<&str>) -> Vec<Holding> {
    let reserve = pots.reserve();
    let known = pots.known_rates();
    let mut days: BTreeMap<String, Option<Vec<hashpool::Epoch>>> = BTreeMap::new();
    let mut fresh = BTreeMap::new();
    let mut out = Vec::new();
    for (unit, ehash) in reserve.held() {
        let Some(mint) = reserve
            .unit_mints
            .get(&unit)
            .cloned()
            .or_else(|| main_mint.map(str::to_string))
        else {
            continue;
        };
        if !days.contains_key(&mint) {
            let read = tokio::time::timeout(POOL_TIMEOUT, hashpool::Client::new(&mint).epochs())
                .await
                .ok()
                .and_then(Result::ok);
            days.insert(mint.clone(), read);
        }
        let day = days[&mint]
            .iter()
            .flatten()
            .find(|e| e.unit == unit)
            .cloned();
        let rate = day
            .as_ref()
            .and_then(|d| hashpool::tih_per_ehash(d.share_scale));
        if let Some(r) = rate {
            fresh.insert(unit.clone(), r);
        }
        out.push(Holding {
            mint,
            tih_per_ehash: rate.or_else(|| known.get(&unit).copied()),
            stage: day.map(|d| d.stage().to_string()),
            unit,
            ehash,
        });
    }
    pots.note_rates(&fresh);
    out
}

/// TiH per ehash of each unit the reserve holds, for seeding a pot.
pub fn rates_of(holdings: &[Holding]) -> BTreeMap<String, u64> {
    holdings
        .iter()
        .filter_map(|h| h.tih_per_ehash.map(|r| (h.unit.clone(), r)))
        .collect()
}

/// Count the rule's terms for the operator's mine, hold sales while it
/// has a gap and the reserve is `on`, and keep the result for
/// [`last`]. `None` until the epoch clock and planner are ready.
pub async fn refresh(epochs: &Epochs, capacity: &CapacityBook, on: bool) -> Option<Status> {
    let status = count(epochs, on).await;
    let held = status.as_ref().filter(|s| s.selling_held);
    capacity.set_reserve_hold(held.map(|s| s.coverage.gap_tih));
    epochs.set_sales_hold(held.map(|s| {
        format!(
            "the mine is holding sales: it owes {:.0} TiH more than its planned supply and ehash reserve cover, and is mining them into the reserve first",
            s.coverage.gap_tih
        )
    }));
    if let (Some(s), Some(h)) = (&status, HISTORY.get()) {
        h.record(s);
    }
    store(status.clone());
    status
}

async fn count(epochs: &Epochs, on: bool) -> Option<Status> {
    let pots = crate::expired::reserve_pots()?;
    let clock = epochs.clock()?;
    let queued = pots.queued_tih();
    let rows = epochs.plan_with(queued as f64)?;
    let last_epoch = rows.last().map_or(clock.current(), |r| r.epoch);
    let dated_beyond: u64 = epochs
        .dated()
        .into_iter()
        .filter(|(e, _)| *e > last_epoch)
        .map(|(_, t)| t)
        .sum();
    let pool = crate::expired::operator();
    let pools: Vec<String> = pool
        .as_ref()
        .map(|p| p.pools().into_iter().map(|(m, _)| m).collect())
        .unwrap_or_default();
    let all = holdings(&pots, pool.as_ref().map(|p| p.config.mint_url.as_str())).await;
    let (counted, elsewhere): (Vec<_>, Vec<_>) =
        all.into_iter().partition(|h| pools.contains(&h.mint));
    let coverage = coverage(&rows, dated_beyond as f64, &counted);
    let reserve = pots.reserve();
    Some(Status {
        on,
        selling_held: on && !coverage.solvent,
        coverage,
        queued_expired_tih: queued,
        pools,
        holdings: counted,
        elsewhere,
        mined_tih: reserve.opened_tih,
        seeded: reserve.seeded,
        epoch: clock.current(),
        horizon_hours: epochs.horizon_hours(),
        updated_ms: now_ms(),
    })
}

/// The public view of the rule.
pub fn view(on: bool) -> Value {
    let Some(s) = last() else {
        return json!({
            "on": on,
            "ready": false,
        });
    };
    let mut v = serde_json::to_value(&s).unwrap_or_default();
    v["on"] = json!(on);
    v["ready"] = json!(true);
    v["planned_supply_note"] = json!(PLAN_NOTE);
    v["rule"] = json!("owed_tih <= planned_supply_tih + reserve_tih");
    // Every 10 minutes for a week, as counted then; the last is now.
    let mut points = HISTORY.get().map(History::points).unwrap_or_default();
    if points.last().is_none_or(|p| p.t_ms < s.updated_ms) {
        points.push(Point {
            t_ms: s.updated_ms,
            owed: s.coverage.owed_tih,
            supply: s.coverage.planned_supply_tih,
            reserve: s.coverage.reserve_tih,
            gap: s.coverage.gap_tih,
            on,
        });
    }
    v["history"] = json!(points);
    v
}

/// Whether the reserve is on, as the operator set it.
pub type OnFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Count the rule every [`TICK`].
pub async fn run(epochs: Arc<Epochs>, capacity: Arc<CapacityBook>, on: OnFn) {
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if let Some(s) = refresh(&epochs, &capacity, on()).await {
            if s.selling_held {
                tracing::info!(
                    gap_tih = s.coverage.gap_tih,
                    owed_tih = s.coverage.owed_tih,
                    planned_supply_tih = s.coverage.planned_supply_tih,
                    reserve_tih = s.coverage.reserve_tih,
                    "ehash reserve: sales held, mining the gap into the reserve"
                );
            }
        }
    }
}

/// What the public route reads: whether the reserve is on, and whether
/// the operator publishes it.
#[derive(Clone)]
pub struct Public {
    pub on: OnFn,
    pub published: OnFn,
}

/// `GET /v1/hashu/reserve`: the view while the operator publishes it,
/// else 404.
pub fn public_router(p: Public) -> axum::Router {
    axum::Router::new()
        .route("/v1/hashu/reserve", get(public_view))
        .layer(axum::middleware::from_fn(crate::epochs::cors_layer))
        .with_state(p)
}

async fn public_view(State(p): State<Public>) -> Response {
    if !(p.published)() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "this mine doesn't publish its reserve" })),
        )
            .into_response();
    }
    (StatusCode::OK, Json(view((p.on)()))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[tokio::test]
    async fn not_ready_without_a_clock_and_holds_nothing() {
        let epochs = Epochs::open(&[1u8; 32], vec![1], None).unwrap();
        let capacity = CapacityBook::new();
        capacity.set_reserve_hold(Some(5.0));
        epochs.set_sales_hold(Some("held".into()));
        assert!(refresh(&epochs, &capacity, true).await.is_none());
        assert_eq!(capacity.snapshot(0).reserve_gap_tih, None);
        assert_eq!(wanted_tih(), None);
        let v = view(true);
        assert_eq!(
            (v["on"].as_bool(), v["ready"].as_bool()),
            (Some(true), Some(false))
        );
        let hidden = public_router(Public {
            on: Arc::new(|| false),
            published: Arc::new(|| false),
        });
        let r = hidden
            .oneshot(
                Request::get("/v1/hashu/reserve")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let app = public_router(Public {
            on: Arc::new(|| false),
            published: Arc::new(|| true),
        });
        let r = app
            .oneshot(
                Request::get("/v1/hashu/reserve")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.headers().contains_key("access-control-allow-origin"));
        let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["on"], false);
    }

    fn status(t: u64, gap: f64) -> Status {
        Status {
            on: true,
            selling_held: gap > 0.0,
            coverage: Coverage {
                owed_tih: 100.0,
                planned_supply_tih: 80.0,
                reserve_tih: 20.0 - gap,
                gap_tih: gap,
                ..Default::default()
            },
            queued_expired_tih: 0,
            pools: vec![],
            holdings: vec![],
            elsewhere: vec![],
            mined_tih: 0,
            seeded: BTreeMap::new(),
            epoch: 1,
            horizon_hours: 1.0,
            updated_ms: t,
        }
    }

    #[test]
    fn history_keeps_a_point_every_ten_minutes_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reserve-history.json");
        let h = History::open(Some(path.clone()));
        assert!(h.record(&status(1_000, 5.0)));
        assert!(!h.record(&status(1_000 + HISTORY_EVERY_MS - 1, 0.0)));
        assert!(h.record(&status(1_000 + HISTORY_EVERY_MS, 0.0)));
        let again = History::open(Some(path.clone()));
        let pts = again.points();
        assert_eq!(pts.len(), 2);
        assert_eq!(
            (pts[0].gap, pts[0].reserve, pts[0].supply),
            (5.0, 15.0, 80.0)
        );
        // Capped at a week.
        for i in 2..HISTORY_MAX as u64 + 5 {
            again.record(&status(1_000 + i * HISTORY_EVERY_MS, 0.0));
        }
        assert_eq!(again.points().len(), HISTORY_MAX);
        // A damaged file starts over.
        std::fs::write(&path, b"{").unwrap();
        assert!(History::open(Some(path)).points().is_empty());
        assert!(History::open(None).points().is_empty());
    }

    #[test]
    fn rates_skip_units_without_a_scale() {
        let h = |unit: &str, r: Option<u64>| Holding {
            mint: "https://p".into(),
            unit: unit.into(),
            ehash: 1,
            tih_per_ehash: r,
            stage: None,
        };
        let rates = rates_of(&[h("a", Some(32)), h("b", None)]);
        assert_eq!(rates.len(), 1);
        assert_eq!(rates["a"], 32);
    }
}
