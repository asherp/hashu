//! Pool routing controller. ARCHITECTURE.md §4.2, §4.6.
//!
//! Decides which upstream pool each miner connection talks to:
//!
//! - **No active redemption**: the operator's default pool, worker name
//!   passed through untouched.
//! - **Active redemption(s)**: the redeemer's pool, with the miner's
//!   worker name rewritten to the redeemer's `worker_name` in
//!   `mining.authorize` and `mining.submit`. With [`MintHosts`] set, the
//!   worker label becomes the selling mint's host, so the redeemer's pool
//!   shows the rig as e.g. `bc1q….mint.hashu.io` or `acct.alice.hashu.io`
//!   (see [`delivery_worker`]).
//!
//! To change a live connection's route the router *signals* it (see
//! [`Signal`]). In [`SwitchMode::Seamless`] (the default) the connection
//! keeps the miner's socket open, dials and authorizes the new pool
//! behind it, and cuts over with a clean job, translating extranonces so
//! the miner never re-subscribes (see [`crate::stratum::extranonce`]). It
//! reports back with [`Router::switched`] or [`Router::switch_failed`]. A
//! connection that cannot switch in place (not yet authorized, or the
//! new pool's extranonce or version-rolling mask doesn't fit the miner)
//! closes the socket instead, as [`SwitchMode::Reconnect`] always does:
//! the miner reconnects and [`Router::assign`] picks the new route.
//!
//! Strategy is *dedicated assignment* (§4.6 "v1 alternative"): each
//! connection serves exactly one redemption, picked by [`pick_route`]:
//!
//! - **Shares by size.** Each connection's hashrate is an EWMA of its
//!   accepted share work ([`RIG_RATE_TAU`]). Each open order's target is
//!   the mint's rig hashrate split in proportion to the order's size
//!   ([`targets`]), so every order moves the same share of itself per
//!   second and older orders finish first. No target is above the rate
//!   that would finish the order within [`TARGET_RUN`] (more would only
//!   overshoot by about a share per rig plus the switch drain) or the
//!   redeemer's rate cap; the rest goes to the others. Extra rigs stay on
//!   (or go back to) the default pool.
//! - **Placing free rigs.** Free rigs are placed slowest first, so small
//!   orders run on small rigs. An order with no rig takes one first
//!   (oldest first: the line); else the rig goes to the order furthest
//!   below its target.
//! - **Moving placed rigs** ([`rebalance`]). An order keeps its fastest
//!   rig and at least one. Another of its rigs moves to the oldest order
//!   that has had no rig for [`STARVE_AFTER`], or to an order it brings
//!   closer to target when the move cuts both orders' distance from
//!   target by more than [`MOVE_GAIN`] of its rate. Slowest rigs are
//!   offered first; one rig per order per pass.
//! - **Taking turns** ([`TURN`]). Each order's deficit is the hashrate it
//!   was owed by its target minus what it got, summed over time
//!   ([`Inner::deficit`]), never more than a turn ahead; divided by its
//!   target rate it is how far behind schedule the order is. With more
//!   orders than rigs, an order's only rig moves, once it has been there
//!   [`TURN`], to the waiting order furthest behind schedule, if that one
//!   is further behind than its own by over half a turn and its order is
//!   the served one furthest ahead; per mint, no more such hand-overs in
//!   a turn than orders waiting. Equal orders swap every turn; a small
//!   order beside a big one gets turns about as often as its share. Waiting orders
//!   take free and spare rigs furthest behind first, oldest on a tie. So
//!   no order waits for others to finish. A pool that ignored the
//!   starting difficulty the proxy asked for ([`Router::start_difficulty`])
//!   floods each new session with easy shares, so rigs there stay
//!   [`SLOW_START_TURN`]; so does a rig that can only move by
//!   reconnecting, its stay counted from when it is back.
//! - **Fallback pools.** A redemption lists its pool and up to
//!   [`hashu_core::redemption::MAX_FALLBACK_POOLS`] fallbacks. A pool that
//!   can't be dialed, refuses the authorize, drops the session
//!   [`DROP_LIMIT`] times within [`DROP_WINDOW`] (a single drop is
//!   retried: the rig goes back to the same redemption when it
//!   reconnects) or rejects [`REJECT_LIMIT`] shares in a row is marked
//!   down for that redemption
//!   for [`FALLBACK_HOLD`], and its rigs move to the next pool on the
//!   list. Shares on any of its pools fill the same redemption. Once the
//!   hold ends, rigs on a fallback try the earlier pool again (seamless
//!   mode only). With every pool down the rig idles.
//! - **One miner.** It takes turns between the open orders, [`TURN`] at a
//!   time.
//!
//! Splitting one rig's hashrate across orders (§4.6) stays a TODO.
//!
//! The router learns about redemptions by polling
//! [`RedemptionLedger::active`] (see [`Router::reconcile`]). The melt
//! path opens redemptions there and the share-crediting path completes
//! them, so the ledger is the only interface between the three.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hashu_core::redemption::{Redemption, RedemptionId, RedemptionLedger};
use serde_json::Value;
use tokio::sync::{broadcast, watch};

use crate::credit::{ConnectionId, RedemptionBinding};
use crate::efficiency::RigEfficiency;
use crate::home::{HomeConfig, MinerIdentity, REFUSE_NO_HOME};
use crate::sessions::{Session, SessionLog};
use crate::suppliers::{Check, SupplierRegistry};
use hashu_core::availability::DOWN_AFTER;

/// Start of the authorize error for a supplier name with a wrong or
/// missing `pw=`; the name follows.
pub const REFUSE_WRONG_SECRET: &str = "wrong or missing pw= for supplier";
use crate::upstream::normalize_upstream;

/// How long a redeemer's pool that failed (unreachable, refused the
/// authorize, dropped the session or kept rejecting shares) is skipped for
/// that redemption, and how long a connection with no pool left to try
/// stays on its idle pool. Stops a dead pool URL from turning into a
/// reconnect loop on every reconcile tick.
pub const FALLBACK_HOLD: Duration = Duration::from_secs(60);

/// Shares in a row a redeemer's pool may reject, with none accepted,
/// before the proxy treats it as refusing the work and fails over.
pub const REJECT_LIMIT: u32 = 10;
/// A redeemer's pool that closes a session is retried: it is marked down
/// only after it has closed sessions this many times within
/// [`DROP_WINDOW`] (drops within [`DROP_DEBOUNCE`] of each other count
/// once, so a pool restart that closes every rig's session is one drop).
pub const DROP_LIMIT: usize = 3;
/// See [`DROP_LIMIT`].
pub const DROP_WINDOW: Duration = Duration::from_secs(300);
/// See [`DROP_LIMIT`].
pub const DROP_DEBOUNCE: Duration = Duration::from_secs(10);
/// How long a rig whose redemption pool closed its session goes back to
/// that redemption when it reconnects (through hashu-relay, in seconds).
pub const RETURN_WINDOW: Duration = Duration::from_secs(120);

/// How long the rigs on an order should take to finish it. Orders whose
/// assigned hashrate would finish sooner are capped, and a rig fits an
/// order only if it would not finish it sooner on its own share of the
/// order. Rigs join slowest first (see [`Router::reconcile`]), so a small
/// order runs on small rigs: five minutes keeps the overshoot (about a
/// share per rig, and a big rig's share can outweigh a small order) and
/// per-switch costs (a 5 s drain) small against the run, and keeps big
/// rigs free for big orders.
pub const TARGET_RUN: Duration = Duration::from_secs(300);

/// An order with no rig for this long jumps ahead of size matching, and
/// takes a spare rig from an order that has two or more (see [`rescue`]).
/// Short, so a second redemption starts within seconds when the first has
/// rigs to spare. It can't make rigs bounce: a rig moves only to an order
/// with no rig, from one that keeps its fastest, so each move leaves one
/// fewer order without a rig. The few seconds still ride out a rig that
/// reconnects at once: [`Router::assign`] puts it on an order with no rig.
pub const STARVE_AFTER: Duration = Duration::from_secs(10);

/// How long an order whose new pool key is to be primed waits for rigs
/// small enough to prime it (see [`hashu_core::prime`]) before priming is
/// given up and it is mined as any other order.
pub const PRIME_WAIT: Duration = Duration::from_secs(120);

/// A placed rig moves to another order only when that cuts the two
/// orders' summed distance from their targets (see [`targets`]) by more
/// than this share of the rig's rate, so rate noise can't bounce rigs.
pub const MOVE_GAIN: f64 = 0.25;

/// Shortest stay of an order's only rig before it moves to a waiting
/// order further behind its share (see [`rebalance`]). A move is a
/// seamless switch (the miner stays connected; the old pool drains for
/// [`crate::stratum::connection::DRAIN_FOR`]), so a minute keeps that
/// small while a waiting order starts within a minute or two.
pub const TURN: Duration = Duration::from_secs(60);

/// [`TURN`] on a pool that ignored the proxy's starting difficulty (see
/// [`crate::stratum::startdiff`]): it starts each new session low and
/// takes a flood of easy shares while its vardiff climbs, so a rig there
/// stays longer between moves.
pub const SLOW_START_TURN: Duration = Duration::from_secs(300);

/// A pool that starts a session below this share of the difficulty the
/// proxy asked for ignored the request (the hint is rounded down to a
/// power of two, and pools round their own way).
pub const HINT_IGNORED_BELOW: f64 = 0.5;

/// Time constant of the per-connection hashrate EWMA: the mine's reported
/// hashrate is a 5 minute average. Long enough to smooth share noise on
/// small rigs, short enough to notice a rig going offline.
pub const RIG_RATE_TAU: Duration = Duration::from_secs(300);

/// Accepted shares a connection needs before its hashrate is trusted.
pub const MIN_RATE_SHARES: u32 = 4;

/// How long a connection must have been observed before its hashrate is
/// trusted.
pub const MIN_RATE_WINDOW: Duration = Duration::from_secs(10);

/// Exponentially weighted hashrate of one connection, from its accepted
/// shares (`difficulty × 2^32` hashes each). Rate is the decayed work
/// divided by the decayed time observed, so it is unbiased from the first
/// share and falls toward zero when shares stop.
#[derive(Debug, Clone)]
struct RigRate {
    since: Instant,
    last: Instant,
    /// Work as of `last`, decayed with [`RIG_RATE_TAU`].
    decayed_hashes: f64,
    shares: u32,
}

impl RigRate {
    fn new(since: Instant) -> Self {
        Self {
            since,
            last: since,
            decayed_hashes: 0.0,
            shares: 0,
        }
    }

    fn observe(&mut self, hashes: f64, at: Instant) {
        let at = at.max(self.last);
        let tau = RIG_RATE_TAU.as_secs_f64();
        let dt = (at - self.last).as_secs_f64();
        self.decayed_hashes = self.decayed_hashes * (-dt / tau).exp() + hashes;
        self.last = at;
        self.shares = self.shares.saturating_add(1);
    }

    /// Hashes per second as of `now`, or `None` until there is enough to
    /// go on.
    fn rate(&self, now: Instant) -> Option<f64> {
        let elapsed = now.saturating_duration_since(self.since);
        if self.shares < MIN_RATE_SHARES || elapsed < MIN_RATE_WINDOW {
            return None;
        }
        let tau = RIG_RATE_TAU.as_secs_f64();
        let idle = now.saturating_duration_since(self.last).as_secs_f64();
        let work = self.decayed_hashes * (-idle / tau).exp();
        let time = tau * (1.0 - (-elapsed.as_secs_f64() / tau).exp());
        (time > 0.0).then_some(work / time)
    }
}

/// Where a connection's shares go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Operator's default pool. Lines pass through, minus the proxy's
    /// own password options; with an `account` (see
    /// [`Router::set_default_pool`]) the rig authorizes as
    /// `<account>.<rig>` (see [`default_worker`]).
    Default {
        upstream: String,
        account: Option<String>,
    },
    /// The miner's own home pool (see [`crate::home`]): its own user,
    /// its password without the `pool=` option. Credits nothing.
    Home {
        upstream: String,
        worker_name: String,
        worker_password: String,
    },
    /// A redeemer's pool; worker name is rewritten to `worker_name` and
    /// the authorize password to `worker_password`.
    Redemption {
        id: RedemptionId,
        /// Which of the redemption's pools: 0 = its primary, then its
        /// fallbacks in order (see [`Redemption::pools`]).
        pool: usize,
        upstream: String,
        worker_name: String,
        worker_password: String,
    },
}

impl Route {
    /// Upstream to dial: `host:port`, or `tls://host:port` (see
    /// [`crate::upstream::dial`]).
    pub fn upstream(&self) -> &str {
        match self {
            Route::Default { upstream, .. }
            | Route::Home { upstream, .. }
            | Route::Redemption { upstream, .. } => upstream,
        }
    }

    /// The redemption this route serves and which of its pools, if any.
    pub fn redemption_pool(&self) -> Option<(RedemptionId, usize)> {
        match self {
            Route::Redemption { id, pool, .. } => Some((*id, *pool)),
            _ => None,
        }
    }

    /// The redemption this route serves, if any. Shares on a `None`
    /// route are the operator's and credit nothing.
    pub fn redemption_id(&self) -> Option<RedemptionId> {
        match self {
            Route::Default { .. } | Route::Home { .. } => None,
            Route::Redemption { id, .. } => Some(*id),
        }
    }

    /// Rewrite a miner→pool line for this route. On a redemption route,
    /// `mining.authorize` and `mining.submit` carry the redeemer's worker
    /// name instead of the miner's. On the default route the proxy's own
    /// `pool=` / `pw=` options are taken out of the authorize password, so
    /// a secret never reaches a pool, and with an operator account the
    /// user becomes `<account>.<rig>`. Anything else is returned as-is
    /// (`None`).
    pub fn rewrite_miner_line(&self, line: &str) -> Option<String> {
        match (self.credentials(), self) {
            (Some((worker_name, worker_password)), _) => {
                rewrite_worker(line, worker_name, worker_password)
            }
            (
                None,
                Route::Default {
                    account: Some(a), ..
                },
            ) => rewrite_default(line, a),
            (None, _) => strip_default_authorize(line),
        }
    }

    /// The `params` of the miner's own `mining.authorize` as this
    /// route's pool should see them when the route has no credentials of
    /// its own: proxy options stripped, and on the default pool with an
    /// operator account, the user renamed (see [`default_worker`]).
    pub fn passthrough_authorize(&self, params: &Value) -> Value {
        let mut params = crate::home::strip_authorize_params(params);
        if let Route::Default {
            account: Some(a), ..
        } = self
        {
            if let Some(user) = params.get_mut(0) {
                let renamed = default_worker(a, user.as_str().unwrap_or(""));
                *user = Value::String(renamed);
            }
        }
        params
    }

    /// Worker name and password this route authorizes with, or `None`
    /// on the default route (the miner's own are passed through).
    pub fn credentials(&self) -> Option<(&str, &str)> {
        match self {
            Route::Default { .. } => None,
            Route::Home {
                worker_name,
                worker_password,
                ..
            }
            | Route::Redemption {
                worker_name,
                worker_password,
                ..
            } => Some((worker_name, worker_password)),
        }
    }
}

/// Replace `params[0]` of `mining.authorize` / `mining.submit` with
/// `worker`, and the authorize password (`params[1]`) with `password`. Returns `None` if the line is not one of those (or does not
/// parse), meaning "forward unchanged". The rewritten line keeps the
/// trailing newline so it can be written straight to the socket.
pub fn rewrite_worker(line: &str, worker: &str, password: &str) -> Option<String> {
    let mut v: Value = serde_json::from_str(line.trim()).ok()?;
    let method = v.get("method")?.as_str()?;
    let is_authorize = method == "mining.authorize";
    if !is_authorize && method != "mining.submit" {
        return None;
    }
    let params = v.get_mut("params")?.as_array_mut()?;
    let first = params.first_mut()?;
    *first = Value::String(worker.to_string());
    if is_authorize {
        // The miner's password was meant for the default pool; send the
        // redeemer's (`x` unless they gave one).
        match params.get_mut(1) {
            Some(pw) => *pw = Value::String(password.to_string()),
            None => params.push(Value::String(password.to_string())),
        }
    }
    let mut out = serde_json::to_string(&v).ok()?;
    out.push('\n');
    Some(out)
}

/// A `mining.authorize` line with the proxy's own password options
/// removed, or `None` if it isn't one or has none.
fn strip_default_authorize(line: &str) -> Option<String> {
    let mut v: Value = serde_json::from_str(line.trim()).ok()?;
    if v.get("method")?.as_str()? != "mining.authorize" {
        return None;
    }
    let pw = v.get_mut("params")?.get_mut(1)?;
    *pw = Value::String(crate::home::strip_proxy_options(pw.as_str()?)?);
    let mut out = serde_json::to_string(&v).ok()?;
    out.push('\n');
    Some(out)
}

/// A `mining.authorize` or `mining.submit` line for the default pool
/// under the operator's `account`: the user becomes
/// [`default_worker`]`(account, user)` and the authorize password loses
/// the proxy's own options. `None` for any other line.
fn rewrite_default(line: &str, account: &str) -> Option<String> {
    let mut v: Value = serde_json::from_str(line.trim()).ok()?;
    let method = v.get("method")?.as_str()?;
    let is_authorize = method == "mining.authorize";
    if !is_authorize && method != "mining.submit" {
        return None;
    }
    let params = v.get_mut("params")?.as_array_mut()?;
    let first = params.first_mut()?;
    *first = Value::String(default_worker(account, first.as_str().unwrap_or("")));
    if is_authorize {
        if let Some(pw) = params.get_mut(1) {
            if let Some(clean) = pw.as_str().and_then(crate::home::strip_proxy_options) {
                *pw = Value::String(clean);
            }
        }
    }
    let mut out = serde_json::to_string(&v).ok()?;
    out.push('\n');
    Some(out)
}

/// Worker name for one of the operator's rigs on the default pool when
/// the operator names the pool account: the rig's own label (what
/// follows the first `.` of its user, or the whole user if it has none)
/// under `account`. `asherp.bitaxe` under `hashu` is `hashu.bitaxe`;
/// `bitaxe` is `hashu.bitaxe`; an empty user is just `hashu`. So the
/// operator changes accounts without touching the rigs.
pub fn default_worker(account: &str, user: &str) -> String {
    let account = account.trim();
    let user = user.trim();
    let label = user.split_once('.').map_or(user, |(_, l)| l).trim();
    if label.is_empty() {
        account.to_string()
    } else {
        format!("{account}.{label}")
    }
}

/// Clean an operator-typed default pool account: trimmed, `None` if
/// empty. Refused if it has a `.` (the account is what comes before the
/// rig's label), whitespace, a `,` or is longer than 64 characters.
pub fn check_default_account(account: Option<&str>) -> Result<Option<String>, String> {
    let Some(a) = account.map(str::trim).filter(|a| !a.is_empty()) else {
        return Ok(None);
    };
    if a.chars().count() > 64 {
        return Err("account is longer than 64 characters".into());
    }
    if a.contains('.') || a.contains(',') || a.chars().any(char::is_whitespace) {
        return Err("account must not contain '.', ',' or spaces".into());
    }
    Ok(Some(a.to_string()))
}

/// Turn a melt request's `pool_url` into an upstream the proxy can dial
/// (`host:port`, `tls://host:port` for `stratum+ssl://`, or
/// `sv2://host:port/<key>` for `stratum2+tcp://`), or `None` if it can't
/// (no port, a path, or an unknown scheme).
/// See [`crate::upstream::normalize_upstream`].
pub fn upstream_for_pool_url(pool_url: &str) -> Option<String> {
    normalize_upstream(pool_url)
}

/// How the router moves a live connection to a new route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SwitchMode {
    /// Swap the upstream behind the open miner connection (~one pool
    /// round trip), falling back to [`SwitchMode::Reconnect`] for a
    /// connection that can't be switched in place.
    #[default]
    Seamless,
    /// Close the miner's connection; it reconnects onto the new route.
    Reconnect,
}

impl std::str::FromStr for SwitchMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "seamless" => Ok(Self::Seamless),
            "reconnect" | "kick" => Ok(Self::Reconnect),
            other => Err(format!(
                "unknown switch mode {other:?} (expected seamless or reconnect)"
            )),
        }
    }
}

/// What the router wants a live connection to do.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Signal {
    /// Keep going.
    #[default]
    Stay,
    /// Close the miner's connection so it reconnects.
    Kick,
    /// Move to this route without closing the miner's connection, then
    /// call [`Router::switched`] or [`Router::switch_failed`].
    Switch(Route),
}

/// Bookkeeping for one live connection.
struct Binding {
    route: Route,
    signal: watch::Sender<Signal>,
    /// Set when this connection fell back to the default pool (or failed
    /// to reach a redeemer's pool in a seamless switch).
    fell_back_at: Option<Instant>,
    /// Target of a seamless switch in progress.
    pending: Option<Route>,
    /// Hashrate estimate from this connection's accepted shares.
    rate: RigRate,
    /// Where this connection goes while no order needs it: its home pool
    /// (see [`crate::home`]) or the operator's default pool.
    idle: Route,
    /// Supplier key from the miner's authorize, once seen.
    supplier: Option<String>,
    /// Which orders this rig may fill.
    serves: Serves,
    /// The miner's authorize user (e.g. `alice.rig1`), once seen: the
    /// rig's label on the operator's hashrate chart.
    rig: Option<String>,
    /// Which of the live connections sharing `rig` this is (1 = the
    /// first; 0 before `rig` is known), so the hashrate chart can draw
    /// each one (e.g. several rentals under one worker). See
    /// [`Binding::chart_label`].
    slot: u32,
    /// Set when a Stratum relay resumed this miner's session, with the
    /// time the miner connected if the relay said (see
    /// [`crate::sessions`]).
    resumed: Option<Option<u64>>,
    /// The `params` of the miner's `mining.authorize`, once seen, to sort
    /// it again when the rig secret changes. Memory only.
    authorize: Option<Value>,
    /// This connection is a rig that reconnected after a move it
    /// couldn't make in place (see [`Router::reconnecting_to`]): each of
    /// its moves costs a reconnect, so it gets [`SLOW_START_TURN`].
    moves_by_reconnect: bool,
}

impl Binding {
    /// The rig's label on the per-rig hashrate chart: its authorize user,
    /// with `#n` when it is the n-th live connection under that user
    /// (`conn-<n>` before one is seen).
    fn chart_label(&self, conn: ConnectionId) -> String {
        match &self.rig {
            Some(r) if self.slot > 1 => format!("{r}#{}", self.slot),
            Some(r) => r.clone(),
            None => conn.to_string(),
        }
    }
}

/// The lowest slot (from 1) no other live connection under `rig` holds,
/// so a connection that drops and comes back gets its number again.
fn free_slot(conns: &HashMap<ConnectionId, Binding>, rig: &str, conn: ConnectionId) -> u32 {
    let used: std::collections::HashSet<u32> = conns
        .iter()
        .filter(|(c, b)| **c != conn && b.rig.as_deref() == Some(rig))
        .map(|(_, b)| b.slot)
        .collect();
    (1..).find(|n| !used.contains(n)).expect("a free slot")
}

/// Which orders a rig may fill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Serves {
    /// Orders from the operator's own mint (`supplier: None`): Hashu's
    /// rigs, or any unregistered rig when the operator's rigs aren't
    /// named (see [`crate::home::HomeConfig::has_operator`]).
    Operator,
    /// Orders from this registered supplier's mint only.
    Supplier(String),
    /// Orders from the operator's own mint, as this registered miner of
    /// the shared mine: tallied under its name, and not counted in the
    /// operator's own hashrate (its hashes are sold through its offer).
    Shared(String),
    /// None: the rig mines to its home pool and is never borrowed.
    Nobody,
}

impl Serves {
    /// The mint whose orders this rig fills: `Some(None)` for the
    /// operator's, `Some(Some(name))` for a supplier's, `None` for none.
    fn mint(&self) -> Option<Option<String>> {
        match self {
            Serves::Operator | Serves::Shared(_) => Some(None),
            Serves::Supplier(n) => Some(Some(n.clone())),
            Serves::Nobody => None,
        }
    }

    /// Whether a rig with this role may fill `r`.
    pub fn fits(&self, r: &Redemption) -> bool {
        match self {
            Serves::Operator | Serves::Shared(_) => r.supplier.is_none(),
            Serves::Supplier(n) => r.supplier.as_deref() == Some(n.as_str()),
            Serves::Nobody => false,
        }
    }

    fn filter(&self, active: &[Redemption]) -> Vec<Redemption> {
        active.iter().filter(|r| self.fits(r)).cloned().collect()
    }
}

impl Binding {
    /// The route this connection counts towards: where it is heading if
    /// a switch is in progress, else where it is.
    fn effective(&self) -> &Route {
        self.pending.as_ref().unwrap_or(&self.route)
    }

    fn holding(&self) -> bool {
        self.fell_back_at
            .is_some_and(|t| t.elapsed() < FALLBACK_HOLD)
    }

    /// Clear the signal without waking the connection.
    fn quiet(&self) {
        self.signal.send_if_modified(|s| {
            *s = Signal::Stay;
            false
        });
    }
}

#[derive(Default)]
struct Inner {
    conns: HashMap<ConnectionId, Binding>,
    /// When each active redemption last had no rig heading to it, or was
    /// first seen. Drives [`STARVE_AFTER`].
    unserved_since: HashMap<RedemptionId, Instant>,
    /// Work each supplier delivered to redemptions, in hashes.
    delivered: HashMap<String, f64>,
    /// When each (redemption, pool index) last failed. Skipped while
    /// younger than [`FALLBACK_HOLD`].
    pool_down: HashMap<(RedemptionId, usize), Instant>,
    /// Why each (redemption, pool index) was last marked down. Outlives
    /// the hold, so a status page can say why the rigs are on a later
    /// pool for as long as they are.
    pool_why: HashMap<(RedemptionId, usize), String>,
    /// Recent session drops per (redemption, pool index), for
    /// [`DROP_LIMIT`].
    pool_drops: HashMap<(RedemptionId, usize), Vec<Instant>>,
    /// Rigs whose redemption pool closed their session, by rig label: the
    /// redemption they go back to on reconnect (see [`RETURN_WINDOW`]).
    returning: HashMap<String, (RedemptionId, Instant)>,
    /// Rigs closed because they couldn't move to an order in place: the
    /// order they go to when they reconnect (see [`Router::reconnecting_to`]).
    redirects: Vec<Redirect>,
    /// [`Redemption::pools_rev`] last seen per redemption.
    pools_rev: HashMap<RedemptionId, u32>,
    /// Accepted work per rig label since the proxy started, for the
    /// operator's per-rig hashrate chart (see [`Router::rig_work`]).
    rig_work: HashMap<String, RigWork>,
    /// Hosts of the mints served here, for naming delivery workers.
    hosts: MintHosts,
    /// When a rig last stopped filling each mint's orders (Unix ms), by
    /// mint (`None` = the operator's), for [`Router::down_since`].
    served_until: HashMap<Option<String>, u64>,
    /// Most hashrate (hashes/s) some redemptions may take, set by
    /// [`Router::set_rate_cap`]: the mine's own redemptions of expired
    /// epochs ramp up under one.
    rate_caps: HashMap<RedemptionId, f64>,
    /// Per open order, hashes its target (see [`targets`]) owed it minus
    /// the hashes its rigs' rates gave it, summed since it opened: above
    /// zero it is behind its share. Never more than a turn ahead. Decides
    /// whose turn it is.
    deficit: HashMap<RedemptionId, f64>,
    /// Each open order's target rate (see [`targets`]) as of the last
    /// pass, H/s: turns [`Inner::deficit`] into time behind.
    target_rate: HashMap<RedemptionId, f64>,
    /// When [`Inner::deficit`] was last brought up to date.
    deficit_at: Option<Instant>,
    /// The order each rig is on (or heading to), and since when.
    on_since: HashMap<ConnectionId, (RedemptionId, Instant)>,
    /// Redemption pools (redemption, pool index) whose last new session
    /// ignored the proxy's starting difficulty: rigs there get
    /// [`SLOW_START_TURN`].
    /// The value is the difficulty the pool started at then: only a
    /// later session that starts near a hint clearly above it shows the
    /// pool reads hints.
    slow_start: HashMap<(RedemptionId, usize), f64>,
    /// When an order's only rig moved to a waiting order, per mint
    /// (`None` = the operator's), within the last turn.
    last_turn: HashMap<Option<String>, Vec<Instant>>,
}

/// A rig closed so it reconnects onto an order (see
/// [`Router::reconnecting_to`]), told apart by its rig label or address.
#[derive(Debug, Clone)]
struct Redirect {
    rig: Option<String>,
    ip: Option<std::net::IpAddr>,
    id: RedemptionId,
    /// Which orders the rig filled: kept until its authorize says again,
    /// which may come only after its subscribe is answered.
    serves: Serves,
    at: Instant,
}

impl Redirect {
    fn matches(&self, rig: Option<&String>, ip: Option<std::net::IpAddr>) -> bool {
        match (&self.rig, rig) {
            (Some(a), Some(b)) => a == b,
            _ => self.ip.is_some() && self.ip == ip,
        }
    }
}

/// Hosts of the mints whose orders this proxy fills, so a redeemer's pool
/// sees which mint the hashrate came from (see [`delivery_worker`]).
/// Unset (the default) leaves the redeemer's worker name as typed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MintHosts {
    /// The operator's own mint, e.g. `mint.hashu.io`.
    pub operator: Option<String>,
    /// Domain supplier mints are named under: supplier `alice` is
    /// `alice.<suppliers>`, e.g. `alice.hashu.io`.
    pub suppliers: Option<String>,
}

impl MintHosts {
    /// Host of the mint that sold an order: the operator's when
    /// `supplier` is `None`.
    pub fn host_for(&self, supplier: Option<&str>) -> Option<String> {
        match supplier {
            None => self.operator.clone(),
            Some(name) => self.suppliers.as_ref().map(|d| format!("{name}.{d}")),
        }
    }
}

/// Worker name to authorize with on a redeemer's pool: the name as the
/// redeemer typed it when it has a label (anything after the first `.`),
/// so `acct.rig` stays `acct.rig` and Rigly Block Party's
/// `<Rigly's address>.<payout address>` reaches the pool intact. A bare
/// account gets the mint's host as its label: `bc1q…` becomes
/// `bc1q….mint.hashu.io`, `acct` becomes `acct.alice.hashu.io`. Left as
/// typed when there is no host, or when the name looks like an email or
/// Lightning address (`@`).
pub fn delivery_worker(redeemer: &str, host: Option<&str>) -> String {
    let redeemer = redeemer.trim();
    let Some(host) = host.map(str::trim).filter(|h| !h.is_empty()) else {
        return redeemer.to_string();
    };
    if redeemer.is_empty() || redeemer.contains('@') || redeemer.contains('.') {
        return redeemer.to_string();
    }
    format!("{redeemer}.{host}")
}

/// One rig's accepted work since the proxy started.
#[derive(Debug, Clone, Copy)]
struct RigWork {
    hashes: f64,
    last: Instant,
}

/// A rig that has sent no share for this long drops off the per-rig
/// chart. Matches the meter's hour of history.
pub const RIG_WORK_IDLE: Duration = Duration::from_secs(3600);

/// Longest rig label kept; longer authorize users are cut.
const RIG_LABEL_MAX: usize = 64;

/// The rig label for an authorize: its user, trimmed and cut to
/// [`RIG_LABEL_MAX`] characters.
fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

fn rig_label(authorize: &Value) -> Option<String> {
    let user = authorize.get(0)?.as_str()?.trim();
    (!user.is_empty()).then(|| user.chars().take(RIG_LABEL_MAX).collect())
}

/// Shared routing state. One per proxy process.
pub struct Router {
    /// Where idle rigs mine, and under which account (see
    /// [`Router::set_default_pool`]).
    default_pool: Mutex<DefaultPool>,
    ledger: Arc<RedemptionLedger>,
    mode: SwitchMode,
    /// Home pools and how Hashu's own rigs are told apart. The rig secret
    /// in it can change at runtime ([`Router::set_operator_secret`]).
    home: RwLock<HomeConfig>,
    registry: Arc<SupplierRegistry>,
    /// Which addresses redeemers' pools may be on (see
    /// [`crate::upstream::Reach`]). Public only unless the operator allows
    /// private pools (local testing).
    pool_reach: crate::upstream::Reach,
    inner: Mutex<Inner>,
    /// When each rig was connected (see [`crate::sessions`]). Locked
    /// after `inner` when both are needed.
    sessions: Mutex<SessionLog>,
    /// When this router started (Unix ms): before any rig, every mint has
    /// been without rigs since then.
    started_ms: u64,
    /// Operator-stated rig efficiency: each share credited to a
    /// redemption is recorded there with its rig (see
    /// [`crate::efficiency`]).
    efficiency: Option<Arc<RigEfficiency>>,
}

/// The operator's default pool: where rigs with no home pool mine while
/// no order needs them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DefaultPool {
    /// `host:port`, `tls://host:port` or `sv2://…` (see
    /// [`crate::upstream::normalize_upstream`]). Empty: none.
    pub upstream: String,
    /// The pool account the operator's own rigs authorize under
    /// (`<account>.<rig>`, see [`default_worker`]). `None`: each rig's
    /// own user is passed through.
    pub account: Option<String>,
}

/// What a new connection gets from [`Router::assign`].
pub struct Assignment {
    pub conn: ConnectionId,
    pub route: Route,
    /// Changes when the router wants this connection to move: closed so
    /// the miner reconnects ([`Signal::Kick`]), or switched in place
    /// ([`Signal::Switch`]).
    pub signal: watch::Receiver<Signal>,
}

impl Router {
    pub fn new(default_upstream: impl Into<String>, ledger: Arc<RedemptionLedger>) -> Self {
        Self {
            default_pool: Mutex::new(DefaultPool {
                upstream: default_upstream.into(),
                account: None,
            }),
            ledger,
            mode: SwitchMode::default(),
            home: RwLock::new(HomeConfig::off()),
            registry: Arc::new(SupplierRegistry::empty()),
            pool_reach: crate::upstream::Reach::PublicOnly,
            inner: Mutex::new(Inner::default()),
            sessions: Mutex::new(SessionLog::new(unix_ms())),
            started_ms: unix_ms(),
            efficiency: None,
        }
    }

    /// Record the energy behind each share credited to a redemption,
    /// from the operator's stated rig efficiencies.
    pub fn with_efficiency(mut self, efficiency: Arc<RigEfficiency>) -> Self {
        self.efficiency = Some(efficiency);
        self
    }

    /// Let redeemers' pools be on private addresses (loopback, LAN,
    /// container networks). Off by default: a buyer names the pool, so
    /// without this the mine would connect wherever a buyer points it.
    pub fn with_private_pools(mut self, allow: bool) -> Self {
        self.pool_reach = if allow {
            crate::upstream::Reach::Any
        } else {
            crate::upstream::Reach::PublicOnly
        };
        self
    }

    /// Which addresses a dial for `route` may reach: a redeemer's pool is
    /// limited by [`Self::with_private_pools`]; the operator's own
    /// upstreams (default and home pools) may be anywhere.
    pub fn reach_for(&self, route: &Route) -> crate::upstream::Reach {
        match route {
            Route::Redemption { .. } => self.pool_reach,
            Route::Default { .. } | Route::Home { .. } => crate::upstream::Reach::Any,
        }
    }

    /// Give miners home pools (see [`crate::home`]). Off by default.
    pub fn with_home_pools(self, cfg: HomeConfig) -> Self {
        *self.home.write().unwrap_or_else(|e| e.into_inner()) = cfg;
        self
    }

    fn home(&self) -> RwLockReadGuard<'_, HomeConfig> {
        self.home.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Registered suppliers whose rigs fill only their own mint's orders
    /// (see [`crate::suppliers`]). Empty by default.
    pub fn with_suppliers(mut self, registry: Arc<SupplierRegistry>) -> Self {
        self.registry = registry;
        self
    }

    /// Whether the proxy should read each miner's authorize before placing
    /// it: home pools, Hashu's own rigs or suppliers are configured.
    pub fn wants_authorize(&self) -> bool {
        *self.home() != HomeConfig::off() || self.registry.path_configured()
    }

    pub fn home_config(&self) -> HomeConfig {
        self.home().clone()
    }

    /// Set the SHA-256 of the operator's rig secret (`None`: no secret;
    /// with no `HASHU_OPERATOR_WORKER` either, every rig may be borrowed).
    /// With `keep_previous`, rigs connected with the secret it replaces
    /// keep counting as Hashu's, and new ones may still use it, until
    /// none is left (see [`Router::rigs_on_previous_secret`]); without,
    /// they stop counting at once (a leaked secret). Rigs are re-sorted
    /// and moved on the spot.
    pub fn set_operator_secret(&self, sha256: Option<String>, keep_previous: bool) {
        let sha256 = sha256.map(|h| h.trim().to_ascii_lowercase());
        {
            let mut home = self.home.write().unwrap_or_else(|e| e.into_inner());
            let old = home.operator_secret_sha256.take();
            home.operator_secret_previous_sha256 = if keep_previous && old != sha256 {
                old.or(home.operator_secret_previous_sha256.take())
            } else {
                None
            };
            home.operator_secret_sha256 = sha256;
        }
        self.resort_rigs();
        self.retire_previous_secret();
        self.reconcile();
    }

    /// How many connected rigs count as Hashu's only through the previous
    /// rig secret.
    pub fn rigs_on_previous_secret(&self) -> usize {
        let home = self.home().clone();
        if home.operator_secret_previous_sha256.is_none() {
            return 0;
        }
        self.lock()
            .conns
            .values()
            .filter_map(|b| b.authorize.as_ref())
            .filter_map(|p| MinerIdentity::from_params(p, &home))
            .filter(|i| i.previous_secret)
            .count()
    }

    /// Drop the previous rig secret once no connected rig uses it.
    fn retire_previous_secret(&self) {
        if self.home().operator_secret_previous_sha256.is_some()
            && self.rigs_on_previous_secret() == 0
        {
            let mut home = self.home.write().unwrap_or_else(|e| e.into_inner());
            if home.operator_secret_previous_sha256.take().is_some() {
                tracing::info!(
                    "no rig uses the previous rig secret any more; it is no longer accepted"
                );
            }
        }
    }

    /// Work out again which orders each connected rig fills, after the
    /// rules changed (the rig secret). Moving them is [`Router::reconcile`]'s.
    fn resort_rigs(&self) {
        let known: Vec<(ConnectionId, Value)> = self
            .lock()
            .conns
            .iter()
            .filter_map(|(c, b)| Some((*c, b.authorize.clone()?)))
            .collect();
        let pool = self.default_pool();
        let sorted: Vec<(ConnectionId, Serves, Option<Route>)> = known
            .into_iter()
            .map(|(c, p)| {
                let id = MinerIdentity::from_params(&p, &self.home());
                let serves = self.serves(id.as_ref());
                let idle = id
                    .as_ref()
                    .is_some_and(|i| i.home.is_none())
                    .then(|| default_route(&pool, &serves));
                (c, serves, idle)
            })
            .collect();
        let mut inner = self.lock();
        let mut left = Vec::new();
        for (c, serves, idle) in sorted {
            let Some(b) = inner.conns.get_mut(&c) else {
                continue;
            };
            if b.serves != serves {
                if let Some(m) = b.serves.mint() {
                    left.push(m);
                }
                b.serves = serves;
            }
            if let Some(idle) = idle {
                b.idle = idle;
            }
        }
        for m in left {
            inner.served_until.insert(m, unix_ms());
        }
    }

    /// Name the worker on a redeemer's pool after the mint that sold the
    /// order (see [`delivery_worker`]). Off by default.
    pub fn with_mint_hosts(self, hosts: MintHosts) -> Self {
        self.lock().hosts = hosts;
        self
    }

    /// Use `mode` to move live connections (default
    /// [`SwitchMode::Seamless`]).
    pub fn with_switch_mode(mut self, mode: SwitchMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn switch_mode(&self) -> SwitchMode {
        self.mode
    }

    /// Cap redemption `id` at `hps` hashes per second (`None`: no cap).
    /// Rigs stay where they are; a new rig joins a capped order only if it
    /// fits under the cap, unless the order has no rig at all.
    pub fn set_rate_cap(&self, id: RedemptionId, hps: Option<f64>) {
        let mut inner = self.lock();
        match hps {
            Some(h) => inner.rate_caps.insert(id, h.max(0.0)),
            None => inner.rate_caps.remove(&id),
        };
    }

    /// The cap [`Self::set_rate_cap`] put on `id`.
    pub fn rate_cap(&self, id: &RedemptionId) -> Option<f64> {
        self.lock().rate_caps.get(id).copied()
    }

    /// Summed hashrate estimate of the rigs heading to redemption `id`.
    pub fn hashrate_to(&self, id: &RedemptionId) -> f64 {
        let now = Instant::now();
        self.lock()
            .conns
            .values()
            .filter(|b| b.effective().redemption_id() == Some(*id))
            .filter_map(|b| b.rate.rate(now))
            .sum()
    }

    pub fn ledger(&self) -> &Arc<RedemptionLedger> {
        &self.ledger
    }

    /// The default pool's upstream (empty: none).
    pub fn default_upstream(&self) -> String {
        self.default_pool().upstream
    }

    /// The default pool and the account the operator's rigs use there.
    pub fn default_pool(&self) -> DefaultPool {
        self.default_pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Point idle rigs at another default pool or account, without
    /// touching the rigs: each connection idling on the old one moves on
    /// the next [`Router::reconcile`] (in place when seamless), and the
    /// operator's own rigs authorize there as `<account>.<rig>` (see
    /// [`default_worker`]). Rigs serving orders or on their home pools
    /// stay; they come back to the new one.
    pub fn set_default_pool(&self, pool: DefaultPool) {
        {
            let mut cur = self
                .default_pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *cur == pool {
                return;
            }
            tracing::info!(upstream = %pool.upstream, account = ?pool.account, "default pool changed");
            *cur = pool.clone();
        }
        let mut inner = self.lock();
        for b in inner.conns.values_mut() {
            if matches!(b.idle, Route::Default { .. }) {
                b.idle = default_route(&pool, &b.serves);
            }
        }
    }

    /// Pick a route for a newly accepted miner connection.
    pub fn assign(&self, conn: ConnectionId) -> Assignment {
        self.assign_with(conn, None)
    }

    /// Like [`Router::assign`], with the `params` of the miner's
    /// `mining.authorize` when it has already sent it: a miner with a
    /// home pool idles there instead of on the default pool.
    pub fn assign_with(&self, conn: ConnectionId, authorize: Option<&Value>) -> Assignment {
        self.assign_resuming(conn, authorize, false)
    }

    /// Like [`Router::assign_with`]; `resuming` when a Stratum relay is
    /// resuming the miner on this connection (it sent
    /// [`crate::stratum::RESUME_METHOD`]). A rig the router just closed
    /// because it couldn't move in place (see [`Router::reconnecting_to`])
    /// goes straight to that order, so the extranonce it subscribes with
    /// is that pool's. One redirect per closed connection, each used once:
    /// rigs sharing a worker name (and address) each take one. A resumed
    /// connection takes none: a relay resumes rigs the daemon didn't
    /// close for this (it is told to let those reconnect), and moving one
    /// would change the extranonce it keeps.
    pub fn assign_resuming(
        &self,
        conn: ConnectionId,
        authorize: Option<&Value>,
        resuming: bool,
    ) -> Assignment {
        let ip = self.sessions().ip_of(conn);
        let identity = authorize.and_then(|p| MinerIdentity::from_params(p, &self.home()));
        if let Some(why) = identity.as_ref().and_then(|i| i.refused_pool.as_ref()) {
            tracing::warn!(%conn, reason = %why, "ignoring the miner's pool= option");
        }
        let idle = self.idle_route(identity.as_ref());
        let serves = self.serves(identity.as_ref());
        let all = self.routable_active();
        let active = serves.filter(&all);
        let now = Instant::now();
        let mut inner = self.lock();
        inner.track_unserved(&all, now);
        let label = authorize.and_then(rig_label);
        // A rig whose redemption pool just closed its session goes back to
        // that redemption: an ordinary disconnect is retried.
        let back = label.as_ref().and_then(|l| {
            let (id, at) = inner.returning.remove(l)?;
            if now.saturating_duration_since(at) >= RETURN_WINDOW {
                return None;
            }
            let r = active.iter().find(|r| r.id == id)?;
            redemption_route(r, &inner, now)
        });
        inner
            .redirects
            .retain(|d| now.saturating_duration_since(d.at) < RETURN_WINDOW);
        let redirect = match back {
            Some(_) => None,
            None if resuming => None,
            None => inner
                .redirects
                .iter()
                .position(|d| d.matches(label.as_ref(), ip))
                .and_then(|i| {
                    let d = inner.redirects.remove(i);
                    // Its authorize may not be here yet: what it served
                    // before stands until then.
                    let serves = if identity.is_some() {
                        serves.clone()
                    } else {
                        d.serves
                    };
                    let r = serves.filter(&all).into_iter().find(|r| r.id == d.id)?;
                    Some((redemption_route(&r, &inner, now)?, serves))
                }),
        };
        let moves_by_reconnect = redirect.is_some();
        let (route, serves) = match (back, redirect) {
            (Some(r), _) => {
                tracing::info!(%conn, rig = ?label, "rig back from a dropped pool session: retrying the same redemption");
                (r, serves)
            }
            (None, Some((r, serves))) => {
                tracing::info!(%conn, rig = ?label, ?ip, resuming, "rig reconnected after a move it couldn't make in place: placing it on that redemption");
                (r, serves)
            }
            (None, None) => (pick_route(&active, &inner, None, now, &idle), serves),
        };
        let (tx, rx) = watch::channel(Signal::Stay);
        let slot = label
            .as_deref()
            .map_or(0, |r| free_slot(&inner.conns, r, conn));
        inner.conns.insert(
            conn,
            Binding {
                route: route.clone(),
                signal: tx,
                fell_back_at: None,
                pending: None,
                rate: RigRate::new(now),
                idle,
                supplier: identity.map(|i| match &serves {
                    Serves::Supplier(n) | Serves::Shared(n) => n.clone(),
                    _ => i.supplier,
                }),
                serves,
                rig: label,
                slot,
                resumed: None,
                authorize: authorize.cloned(),
                moves_by_reconnect,
            },
        );
        // A rig back from a move it made by reconnecting: its stay on the
        // order counts from now.
        if let Some(id) = route.redemption_id().filter(|_| moves_by_reconnect) {
            inner.on_since.insert(conn, (id, now));
        }
        let rig = inner.conns.get(&conn).and_then(|b| b.rig.clone());
        drop(inner);
        if let Some(rig) = rig {
            self.sessions().open(conn, &rig, unix_ms(), None);
        }
        match &route {
            Route::Redemption { id, upstream, .. } => {
                tracing::info!(%conn, redemption = %id, %upstream, "routing connection to redeemer's pool");
            }
            Route::Home {
                upstream,
                worker_name,
                ..
            } => {
                tracing::info!(%conn, %upstream, worker = %worker_name, "routing connection to the miner's home pool");
            }
            Route::Default { .. } => {}
        }
        Assignment {
            conn,
            route,
            signal: rx,
        }
    }

    /// The redeemer's pool this connection is on could not be dialed:
    /// mark it down for the redemption and move the connection to the
    /// redemption's next healthy fallback pool, or, with none left, to
    /// its idle route (its home pool if it has one, else the default
    /// pool) so the miner keeps working. The redemption stays open.
    pub fn fail_over(&self, conn: ConnectionId, why: &str) -> Route {
        let now = Instant::now();
        let current = self.lock().conns.get(&conn).map(|b| b.route.clone());
        let Some(current) = current else {
            return self.idle_route(None);
        };
        let next = current.redemption_pool().and_then(|(id, pool)| {
            let r = self.ledger.get(&id)?;
            let mut inner = self.lock();
            inner.mark_down(id, pool, now, why);
            redemption_route(&r, &inner, now)
        });
        let mut inner = self.lock();
        match inner.conns.get_mut(&conn) {
            Some(b) => {
                match next {
                    Some(route) => {
                        tracing::warn!(%conn, redemption = ?route.redemption_id().map(|i| i.to_string()), upstream = route.upstream(), "failing over to the redeemer's next pool");
                        b.route = route;
                    }
                    None => {
                        b.route = b.idle.clone();
                        b.fell_back_at = Some(now);
                    }
                }
                b.route.clone()
            }
            None => self.idle_route(None),
        }
    }

    /// The redeemer's pool `route` points at failed for this connection
    /// while it was in use: it closed the session, refused the authorize
    /// or kept rejecting shares. Mark it down for the redemption so this
    /// and other connections move to the next pool on the list (on the
    /// next reconcile, or when the miner reconnects).
    pub fn pool_failed(&self, conn: ConnectionId, route: &Route, why: &str) {
        let Some((id, pool)) = route.redemption_pool() else {
            return;
        };
        tracing::warn!(%conn, redemption = %id, pool, upstream = route.upstream(), reason = %why, "redeemer's pool failed; marking it down");
        self.lock().mark_down(id, pool, Instant::now(), why);
    }

    /// The redeemer's pool `route` points at closed this connection's
    /// session. An ordinary disconnect: the rig goes back to the same
    /// redemption when it reconnects, and the pool is marked down (like
    /// [`Router::pool_failed`]) only once it has closed sessions
    /// [`DROP_LIMIT`] times within [`DROP_WINDOW`].
    pub fn pool_dropped(&self, conn: ConnectionId, route: &Route, why: &str) {
        self.pool_dropped_at(conn, route, why, Instant::now());
    }

    fn pool_dropped_at(&self, conn: ConnectionId, route: &Route, why: &str, now: Instant) {
        let Some((id, pool)) = route.redemption_pool() else {
            return;
        };
        let mut inner = self.lock();
        let drops = inner.pool_drops.entry((id, pool)).or_default();
        drops.retain(|t| now.saturating_duration_since(*t) < DROP_WINDOW);
        if drops
            .last()
            .is_none_or(|t| now.saturating_duration_since(*t) >= DROP_DEBOUNCE)
        {
            drops.push(now);
        }
        let n = drops.len();
        if n >= DROP_LIMIT {
            inner.pool_drops.remove(&(id, pool));
            tracing::warn!(%conn, redemption = %id, pool, upstream = route.upstream(), reason = %why, drops = n, "redeemer's pool keeps closing sessions; marking it down");
            let why = format!("closed the session {n} times ({why})");
            inner.mark_down(id, pool, now, &why);
            return;
        }
        tracing::info!(%conn, redemption = %id, pool, upstream = route.upstream(), reason = %why, drops = n, limit = DROP_LIMIT, "redeemer's pool closed the session; the rig will retry it");
        inner
            .returning
            .retain(|_, (_, t)| now.saturating_duration_since(*t) < RETURN_WINDOW);
        if let Some(rig) = inner.conns.get(&conn).and_then(|b| b.rig.clone()) {
            inner.returning.insert(rig, (id, now));
        }
    }

    /// `conn` is closing because it couldn't move to `target` in place
    /// (its extranonce or version-rolling mask doesn't fit there, or it
    /// wasn't authorized yet). When the miner reconnects within
    /// [`RETURN_WINDOW`], [`Router::assign_resuming`] places it on
    /// `target`'s redemption before its subscribe is answered, instead of
    /// on its idle pool, from where it would be moved and closed again.
    /// The rig is told apart by its label, else by its address.
    pub fn reconnecting_to(&self, conn: ConnectionId, target: &Route) {
        let Some(id) = target.redemption_id() else {
            return;
        };
        let ip = self.sessions().ip_of(conn);
        let now = Instant::now();
        let mut inner = self.lock();
        let Some(b) = inner.conns.get(&conn) else {
            return;
        };
        let (rig, serves) = (b.rig.clone(), b.serves.clone());
        if rig.is_none() && ip.is_none() {
            return;
        }
        inner
            .redirects
            .retain(|d| now.saturating_duration_since(d.at) < RETURN_WINDOW);
        inner.redirects.push(Redirect {
            rig,
            ip,
            id,
            serves,
            at: now,
        });
    }

    /// Whether a rig closed by [`Router::reconnecting_to`] may reconnect
    /// soon: the proxy then reads each new miner's authorize before
    /// placing it, so the rig can be recognised.
    pub fn expects_reconnects(&self) -> bool {
        let now = Instant::now();
        self.lock()
            .redirects
            .iter()
            .any(|d| now.saturating_duration_since(d.at) < RETURN_WINDOW)
    }

    /// The miner's authorize arrived after the connection was placed
    /// (firmware that waits for the subscribe answer): remember who it
    /// is, and its home pool for when it next goes idle.
    pub fn identify(&self, conn: ConnectionId, authorize: &Value) {
        let Some(id) = MinerIdentity::from_params(authorize, &self.home()) else {
            return;
        };
        let idle = self.idle_route(Some(&id));
        let serves = self.serves(Some(&id));
        let mut inner = self.lock();
        let slot = rig_label(authorize).map_or(0, |r| free_slot(&inner.conns, &r, conn));
        if let Some(b) = inner.conns.get_mut(&conn) {
            if b.authorize.is_none() {
                b.authorize = Some(authorize.clone());
            }
            if b.rig.is_none() {
                b.rig = rig_label(authorize);
                b.slot = slot;
                if let Some(rig) = &b.rig {
                    self.sessions().open(conn, rig, unix_ms(), b.resumed);
                }
            }
            if b.supplier.is_none() {
                b.supplier = Some(match &serves {
                    Serves::Supplier(n) | Serves::Shared(n) => n.clone(),
                    _ => id.supplier,
                });
            }
            // A rig that changes role stops filling its old mint's orders.
            let left = (b.serves != serves).then(|| b.serves.mint()).flatten();
            b.serves = serves;
            if matches!(b.idle, Route::Default { .. }) && matches!(idle, Route::Home { .. }) {
                tracing::info!(%conn, upstream = idle.upstream(), "miner has a home pool; it goes there after its next redemption or reconnect");
                b.idle = idle;
            } else if matches!(b.idle, Route::Default { .. }) {
                // One of the operator's rigs now known: it takes the
                // operator's account on the default pool (moved on the
                // next reconcile).
                b.idle = default_route(&self.default_pool(), &b.serves);
            }
            if let Some(mint) = left {
                inner.served_until.insert(mint, unix_ms());
            }
        }
    }

    /// `Some(reason)` if a miner with this authorize must be refused: a
    /// registered supplier's name with a wrong or missing `pw=`, or a
    /// miner with no home pool when there is no default pool to idle on.
    pub fn refusal(&self, authorize: &Value) -> Option<String> {
        let id = MinerIdentity::from_params(authorize, &self.home())?;
        if id.named_like_operator {
            tracing::warn!(user = ?authorize.get(0), "rig is named like Hashu's (HASHU_OPERATOR_WORKER) but has no pw=<operator secret>, so it is never borrowed: add the secret to its password and set HASHU_OPERATOR_SECRET_SHA256");
        }
        // Hashu's own rigs never need a supplier secret, even if the
        // registry lists a supplier under the same name.
        if !id.operator {
            if let Check::WrongSecret(n) = self.registry.check(&id.supplier, id.secret.as_deref()) {
                return Some(format!("{REFUSE_WRONG_SECRET} {n}"));
            }
        }
        (id.home.is_none() && self.default_upstream().trim().is_empty())
            .then(|| REFUSE_NO_HOME.to_string())
    }

    /// Which orders a miner may fill. With Hashu's own rigs named, a
    /// miner not yet identified fills none.
    fn serves(&self, identity: Option<&MinerIdentity>) -> Serves {
        let open = !self.home().has_operator();
        let Some(i) = identity else {
            return if open {
                Serves::Operator
            } else {
                Serves::Nobody
            };
        };
        if self.loops_back(&i.user) {
            return Serves::Nobody;
        }
        if i.operator {
            return Serves::Operator;
        }
        if let Check::Verified(n) = self.registry.check(&i.supplier, i.secret.as_deref()) {
            if self.registry.is_shared(&n) {
                return Serves::Shared(n);
            }
            return Serves::Supplier(n);
        }
        if open {
            Serves::Operator
        } else {
            Serves::Nobody
        }
    }

    /// Whether a miner authorizing as `user` is this mine's own work
    /// coming back: `user` is the worker name the mine itself sends to an
    /// active redemption's pool, so that pool leads back here. Such a
    /// miner fills no orders and counts for no mint: borrowing it would
    /// fill a redemption with its own work (and dial the loop again).
    fn loops_back(&self, user: &str) -> bool {
        let user = user.trim();
        if user.is_empty() {
            return false;
        }
        let active = self.routable_active();
        let hosts = self.lock().hosts.clone();
        let hit = active.iter().find(|r| {
            let host = hosts.host_for(r.supplier.as_deref());
            r.pools()
                .iter()
                .any(|p| delivery_worker(&p.worker_name, host.as_deref()) == user)
        });
        if let Some(r) = hit {
            tracing::warn!(redemption = %r.id, %user, "miner's user is the worker this mine sends to the redemption's pool: its pool leads back here, so the rig is not borrowed");
        }
        hit.is_some()
    }

    /// How the operator's own rigs are told apart (see
    /// [`HomeConfig::rig_naming`]).
    pub fn rig_naming(&self) -> Value {
        let mut n = self.home().rig_naming();
        n["previous_secret_rigs"] = Value::from(self.rigs_on_previous_secret());
        n
    }

    /// Live hashrate (hashes per second) of a registered supplier's
    /// verified rigs: what its mint can sell against.
    pub fn supplier_hashrate(&self, name: &str) -> f64 {
        let now = Instant::now();
        self.lock()
            .conns
            .values()
            .filter(|b| b.serves == Serves::Supplier(name.to_string()))
            .filter_map(|b| b.rate.rate(now))
            .sum()
    }

    /// Live hashrate (H/s) of each shared-mine miner's verified rigs, by
    /// name: what each can offer against. Miners with no measured rig yet
    /// are left out.
    pub fn shared_miner_rates(&self) -> Vec<(String, f64)> {
        let now = Instant::now();
        let mut out: std::collections::BTreeMap<String, f64> = Default::default();
        for b in self.lock().conns.values() {
            if let (Serves::Shared(n), Some(r)) = (&b.serves, b.rate.rate(now)) {
                *out.entry(n.clone()).or_default() += r;
            }
        }
        out.into_iter().collect()
    }

    /// The registered suppliers and shared-mine miners.
    pub fn registry(&self) -> &Arc<SupplierRegistry> {
        &self.registry
    }

    /// Summed measured hashrate (H/s) of rigs that fill the operator's own
    /// mint's orders: Hashu's rigs, or any unregistered rig when no operator
    /// worker is set. Home-pool-only and supplier rigs are not counted.
    pub fn operator_hashrate(&self) -> f64 {
        let now = Instant::now();
        self.lock()
            .conns
            .values()
            .filter(|b| b.serves == Serves::Operator)
            .filter_map(|b| b.rate.rate(now))
            .sum()
    }

    /// Where a miner with `identity` goes while no order needs it.
    fn idle_route(&self, identity: Option<&MinerIdentity>) -> Route {
        match identity.and_then(|i| i.home.as_ref()) {
            Some(h) => Route::Home {
                upstream: h.upstream.clone(),
                worker_name: h.worker_name.clone(),
                worker_password: h.worker_password.clone(),
            },
            None => default_route(&self.default_pool(), &self.serves(identity)),
        }
    }

    /// Per-supplier view: live connections, their summed hashrate, and
    /// the work delivered to redemptions since the proxy started.
    pub fn suppliers(&self) -> Vec<SupplierView> {
        let now = Instant::now();
        let inner = self.lock();
        let mut out: HashMap<String, SupplierView> = HashMap::new();
        let view = |k: &str| SupplierView {
            supplier: k.to_string(),
            connections: 0,
            hashrate: 0.0,
            home_upstream: None,
            delivered_hashes: 0.0,
            verified: false,
        };
        for b in inner.conns.values() {
            let Some(k) = &b.supplier else { continue };
            let v = out.entry(k.clone()).or_insert_with(|| view(k));
            v.connections += 1;
            v.verified |= matches!(b.serves, Serves::Supplier(_) | Serves::Shared(_));
            v.hashrate += b.rate.rate(now).unwrap_or(0.0);
            if let Route::Home { upstream, .. } = &b.idle {
                v.home_upstream = Some(upstream.clone());
            }
        }
        for (k, h) in &inner.delivered {
            out.entry(k.clone())
                .or_insert_with(|| view(k))
                .delivered_hashes = *h;
        }
        let mut v: Vec<SupplierView> = out.into_values().collect();
        v.sort_by(|a, b| {
            b.delivered_hashes
                .total_cmp(&a.delivered_hashes)
                .then(a.supplier.cmp(&b.supplier))
        });
        v
    }

    /// Forget a connection once it has closed.
    pub fn release(&self, conn: ConnectionId) {
        let mut inner = self.lock();
        if let Some(b) = inner.conns.remove(&conn) {
            if let Some(mint) = b.serves.mint() {
                inner.served_until.insert(mint, unix_ms());
            }
        }
        self.sessions().close(conn, unix_ms());
        drop(inner);
        self.retire_previous_secret();
    }

    /// Since when (Unix ms) no rig has been connected to fill `mint`'s
    /// orders (`None` = the operator's mint), once that has lasted
    /// [`DOWN_AFTER`]; `None` while one is connected or for less than
    /// that. See [`hashu_core::availability`].
    pub fn down_since(&self, mint: Option<&str>) -> Option<u64> {
        self.down_since_at(mint, unix_ms())
    }

    fn down_since_at(&self, mint: Option<&str>, now: u64) -> Option<u64> {
        let inner = self.lock();
        let key = mint.map(str::to_string);
        if inner
            .conns
            .values()
            .any(|b| b.serves.mint().as_ref() == Some(&key))
        {
            return None;
        }
        let since = inner
            .served_until
            .get(&key)
            .copied()
            .unwrap_or(self.started_ms);
        (now.saturating_sub(since) >= DOWN_AFTER.as_millis() as u64).then_some(since)
    }

    /// Connection `conn` comes from `ip`, recorded with its rig's session:
    /// the TCP peer (`relayed` false), or the miner's own address passed on
    /// by a relay in front of the daemon (`relayed` true, believed only on
    /// a connection from a private network; see
    /// [`crate::sessions::SessionLog::set_ip`]).
    pub fn peer(&self, conn: ConnectionId, ip: std::net::IpAddr, relayed: bool) {
        self.sessions().set_ip(conn, ip, relayed);
    }

    /// A Stratum relay resumed this connection's miner, which first
    /// connected at `since` (Unix ms) if the relay said: it continues that
    /// miner's session rather than starting one.
    pub fn resumed(&self, conn: ConnectionId, since: Option<u64>) {
        let mut inner = self.lock();
        let Some(b) = inner.conns.get_mut(&conn) else {
            return;
        };
        b.resumed = Some(since);
        if b.rig.is_some() {
            self.sessions().resumed(conn, unix_ms(), since);
        }
    }

    /// The daemon is stopping: connections closing from now on leave their
    /// rigs' sessions open, to be resumed through the relay.
    pub fn begin_shutdown(&self) {
        self.sessions().begin_shutdown();
    }

    /// Rig sessions open at or after `from_ms`, and since when sessions
    /// are recorded (Unix ms).
    pub fn rig_sessions(&self, from_ms: u64) -> (Vec<Session>, u64) {
        let mut log = self.sessions();
        (log.list(unix_ms(), from_ms), log.since_ms())
    }

    /// Carry on sessions saved by an earlier run (see
    /// [`SessionLog::restore`]).
    pub fn restore_sessions(&self, saved: Vec<Session>, alive_ms: u64, since_ms: u64) {
        self.sessions()
            .restore(saved, alive_ms, since_ms, unix_ms());
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, SessionLog> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record an accepted share of bdiff `difficulty` from `conn`, on any
    /// route, for its hashrate estimate. A share sent for a redemption
    /// (`bound_to`) also counts as work delivered by the connection's
    /// supplier.
    pub fn observe_share(
        &self,
        conn: ConnectionId,
        difficulty: f64,
        bound_to: Option<RedemptionId>,
    ) {
        self.observe_share_at(conn, difficulty, Instant::now(), bound_to);
    }

    fn observe_share_at(
        &self,
        conn: ConnectionId,
        difficulty: f64,
        at: Instant,
        bound_to: Option<RedemptionId>,
    ) {
        let hashes = hashu_core::redemption::hashes_for_difficulty(difficulty) as f64;
        let mut inner = self.lock();
        let Some(b) = inner.conns.get_mut(&conn) else {
            return;
        };
        b.rate.observe(hashes, at);
        let rig = b.rig.clone().unwrap_or_else(|| conn.to_string());
        let label = b.chart_label(conn);
        let supplier = bound_to.and(b.supplier.clone());
        if let Some(k) = supplier {
            *inner.delivered.entry(k).or_default() += hashes;
        }
        let w = inner.rig_work.entry(label).or_insert(RigWork {
            hashes: 0.0,
            last: at,
        });
        w.hashes += hashes;
        w.last = w.last.max(at);
        drop(inner);
        if let (Some(id), Some(e)) = (bound_to, &self.efficiency) {
            e.record(id, &rig, hashes);
        }
    }

    /// Measured hashrate (H/s) of each rig filling the operator's own
    /// mint's orders (the rigs [`Self::operator_hashrate`] sums), by rig
    /// label. Rigs without enough shares for a rate are left out.
    pub fn operator_rig_rates(&self) -> Vec<(String, f64)> {
        let now = Instant::now();
        let inner = self.lock();
        let mut v: Vec<(String, f64)> = inner
            .conns
            .iter()
            .filter(|(_, b)| b.serves == Serves::Operator)
            .filter_map(|(conn, b)| {
                let rate = b.rate.rate(now)?;
                Some((b.rig.clone().unwrap_or_else(|| conn.to_string()), rate))
            })
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// Accepted work (hashes) of each rig since the proxy started, keyed
    /// by its authorize user (`conn-<n>` before one is seen), sorted by
    /// label. Connections live at once under one user are kept apart as
    /// `user`, `user#2`, `user#3`… (e.g. rentals sharing a worker name).
    /// Reconnects under the same user add to the same rig, the first free
    /// number again. Rigs with no share for [`RIG_WORK_IDLE`] are
    /// forgotten.
    pub fn rig_work(&self) -> Vec<(String, f64)> {
        let now = Instant::now();
        let mut inner = self.lock();
        inner
            .rig_work
            .retain(|_, w| now.saturating_duration_since(w.last) < RIG_WORK_IDLE);
        let mut v: Vec<(String, f64)> = inner
            .rig_work
            .iter()
            .map(|(k, w)| (k.clone(), w.hashes))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// Each rig's work with how long ago its last share came, for saving
    /// across a restart ([`Self::restore_rig_work`]).
    pub fn rig_work_saved(&self) -> Vec<(String, f64, Duration)> {
        let now = Instant::now();
        let inner = self.lock();
        let mut v: Vec<(String, f64, Duration)> = inner
            .rig_work
            .iter()
            .filter(|(_, w)| now.saturating_duration_since(w.last) < RIG_WORK_IDLE)
            .map(|(k, w)| (k.clone(), w.hashes, now.saturating_duration_since(w.last)))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// Carry on rig totals saved by an earlier run: `(label, hashes, time
    /// since its last share)`. Rigs idle for [`RIG_WORK_IDLE`] are skipped.
    /// Adds to work already counted under the same label.
    pub fn restore_rig_work(&self, saved: Vec<(String, f64, Duration)>) {
        let now = Instant::now();
        let mut inner = self.lock();
        for (rig, hashes, idle) in saved {
            if idle >= RIG_WORK_IDLE || !hashes.is_finite() || hashes <= 0.0 {
                continue;
            }
            let last = now.checked_sub(idle).unwrap_or(now);
            let w = inner
                .rig_work
                .entry(rig)
                .or_insert(RigWork { hashes: 0.0, last });
            w.hashes += hashes;
            w.last = w.last.max(last);
        }
    }

    /// Estimated hashrate of a live connection in hashes per second, once
    /// it has enough shares (see [`MIN_RATE_SHARES`]).
    pub fn hashrate_of(&self, conn: ConnectionId) -> Option<f64> {
        self.lock()
            .conns
            .get(&conn)
            .and_then(|b| b.rate.rate(Instant::now()))
    }

    /// The rigs each redemption's hashrate comes from right now: live
    /// connections routed to it, as `(rig label, hashrate estimate)`.
    /// The label is the authorize user (`conn-<n>` before one is seen);
    /// the estimate is `None` until the rig has enough shares. Sorted by
    /// label within each redemption.
    pub fn rigs_by_redemption(&self) -> HashMap<RedemptionId, Vec<(String, Option<f64>)>> {
        let now = Instant::now();
        let inner = self.lock();
        let mut out: HashMap<RedemptionId, Vec<(String, Option<f64>)>> = HashMap::new();
        for (conn, b) in &inner.conns {
            if let Some(id) = b.route.redemption_id() {
                out.entry(id)
                    .or_default()
                    .push((b.chart_label(*conn), b.rate.rate(now)));
            }
        }
        for v in out.values_mut() {
            v.sort_by(|a, b| a.0.cmp(&b.0));
        }
        out
    }

    /// When each open order of a mint (`None` = the operator's) should
    /// start getting hashrate, and when a new one would. See
    /// [`RigQueue`].
    pub fn rig_queue(&self, mint: Option<&str>) -> RigQueue {
        self.rig_queue_at(mint, Instant::now())
    }

    fn rig_queue_at(&self, mint: Option<&str>, now: Instant) -> RigQueue {
        let want = Some(mint.map(str::to_string));
        let serves = |b: &Binding| b.serves.mint() == want;
        let active: Vec<Redemption> = self
            .routable_active()
            .into_iter()
            .filter(|r| r.supplier.as_deref() == mint)
            .collect();
        let inner = self.lock();
        let rigs: Vec<Rig> = inner
            .conns
            .iter()
            .filter(|(_, b)| serves(b))
            .map(|(c, b)| Rig {
                on: b.effective().redemption_id(),
                rate: b.rate.rate(now),
                stint: inner
                    .on_since
                    .get(c)
                    .map_or(Duration::ZERO, |(_, t)| now.saturating_duration_since(*t)),
                turn: inner.turn_of(*c),
            })
            .collect();
        let orders: Vec<QueuedOrder> = active
            .iter()
            .map(|r| QueuedOrder {
                id: r.id,
                remaining: r.target_hashes.saturating_sub(r.accumulated_hashes) as f64,
                waited: inner
                    .unserved_since
                    .get(&r.id)
                    .map(|t| now.saturating_duration_since(*t))
                    .unwrap_or_default(),
                routable: redemption_route(r, &inner, now).is_some(),
            })
            .collect();
        let (sim_orders, sim_rigs, turns) = sim_input(&active, &inner, &serves, now);
        drop(inner);
        let mut q = estimate_starts(&orders, &rigs);
        let ids: Vec<RedemptionId> = active.iter().map(|r| r.id).collect();
        let done = crate::eta::finish_times(sim_orders, sim_rigs, turns);
        for (id, f) in ids.iter().zip(done) {
            if let Some(o) = q.orders.get_mut(id) {
                o.finish_s = f;
            }
        }
        q
    }

    /// Seconds until each open (unpaused) order of every mint should be
    /// filled; orders with no estimate are left out. See [`crate::eta`].
    pub fn finish_times(&self) -> HashMap<RedemptionId, f64> {
        let mut mints: Vec<Option<String>> = self
            .routable_active()
            .into_iter()
            .map(|r| r.supplier)
            .collect();
        mints.sort();
        mints.dedup();
        let now = Instant::now();
        mints
            .iter()
            .flat_map(|m| self.rig_queue_at(m.as_deref(), now).orders)
            .filter_map(|(id, o)| Some((id, o.finish_s?)))
            .collect()
    }

    /// Seconds until a redemption of each of `amounts` (hashes), opened
    /// now on a mint (`None` = the operator's), should be filled,
    /// alongside the open ones; `None` where there is no estimate. See
    /// [`crate::eta`].
    pub fn new_order_finishes(&self, mint: Option<&str>, amounts: &[f64]) -> Vec<Option<f64>> {
        self.new_order_finishes_at(mint, amounts, Instant::now())
    }

    fn new_order_finishes_at(
        &self,
        mint: Option<&str>,
        amounts: &[f64],
        now: Instant,
    ) -> Vec<Option<f64>> {
        let want = Some(mint.map(str::to_string));
        let serves = |b: &Binding| b.serves.mint() == want;
        let active: Vec<Redemption> = self
            .routable_active()
            .into_iter()
            .filter(|r| r.supplier.as_deref() == mint)
            .collect();
        let inner = self.lock();
        let (orders, rigs, turns) = sim_input(&active, &inner, &serves, now);
        drop(inner);
        amounts
            .iter()
            .map(|a| {
                let mut o = orders.clone();
                o.push(crate::eta::SimOrder {
                    size: *a,
                    remaining: *a,
                    rate_cap: None,
                    deficit: 0.0,
                    waited: 0.0,
                    routable: true,
                });
                crate::eta::finish_times(o, rigs.clone(), turns.clone())
                    .pop()
                    .flatten()
            })
            .collect()
    }

    /// A connection that just switched to `route` asked the pool for
    /// starting difficulty `hint`, and the pool set `pool`. Logged, and a
    /// redemption pool that ignored the hint gets longer turns
    /// ([`SLOW_START_TURN`]).
    pub fn start_difficulty(&self, conn: ConnectionId, route: &Route, hint: u64, pool: f64) {
        let hint_f = hint as f64;
        let ignored = pool < hint_f * HINT_IGNORED_BELOW;
        tracing::info!(%conn, upstream = route.upstream(), hint, pool, ignored, "pool's starting difficulty");
        let Some(key) = route.redemption_pool() else {
            return;
        };
        let mut inner = self.lock();
        if ignored {
            inner.slow_start.insert(key, pool);
        } else if let Some(&floor) = inner.slow_start.get(&key) {
            // A small rig's hint can sit at or below the pool's own
            // fixed start, so starting there proves nothing: only a hint
            // clearly above where the pool started before, and met,
            // clears the flag.
            if hint_f > floor / HINT_IGNORED_BELOW {
                inner.slow_start.remove(&key);
            }
        }
    }

    /// Whether pool `pool` of redemption `id` ignored the starting
    /// difficulty on its last new session (see [`Router::start_difficulty`]).
    pub fn ignores_start_difficulty(&self, id: RedemptionId, pool: usize) -> bool {
        self.lock().slow_start.contains_key(&(id, pool))
    }

    /// Current route of a live connection.
    pub fn route_of(&self, conn: ConnectionId) -> Option<Route> {
        self.lock().conns.get(&conn).map(|b| b.route.clone())
    }

    /// A seamless switch finished: `conn` now sends its shares to
    /// `route`.
    pub fn switched(&self, conn: ConnectionId, route: Route) {
        if let Some(b) = self.lock().conns.get_mut(&conn) {
            if route.redemption_id().is_some() {
                b.fell_back_at = None;
            }
            b.route = route;
            b.pending = None;
            b.quiet();
        }
    }

    /// A seamless switch to `target` failed and `conn` stayed where it
    /// was. A redeemer's pool that failed is marked down for that
    /// redemption for [`FALLBACK_HOLD`], so the next reconcile tries its
    /// next fallback pool; with none left, this connection is not moved
    /// to a redemption for that long.
    pub fn switch_failed(&self, conn: ConnectionId, target: &Route, why: &str) {
        let now = Instant::now();
        let left = target.redemption_pool().and_then(|(id, pool)| {
            let r = self.ledger.get(&id)?;
            let mut inner = self.lock();
            inner.mark_down(id, pool, now, why);
            redemption_route(&r, &inner, now)
        });
        if let Some(b) = self.lock().conns.get_mut(&conn) {
            b.pending = None;
            if target.redemption_id().is_some() && left.is_none() {
                b.fell_back_at = Some(now);
            }
            b.quiet();
        }
    }

    /// Compare live connections against the ledger and signal any whose
    /// route is stale:
    ///
    /// - bound to a redemption that has completed (or vanished) → to the
    ///   next redemption waiting for hashrate, else the default pool;
    /// - on the default pool while some redemption is waiting for
    ///   hashrate → onto that redemption.
    ///
    /// In [`SwitchMode::Seamless`] the connection is told where to go
    /// ([`Signal::Switch`]); in [`SwitchMode::Reconnect`] it is kicked and
    /// [`Router::assign`] places it on reconnect. A connection already
    /// switching or kicked is left alone. Returns how many connections
    /// were signalled.
    pub fn reconcile(&self) -> usize {
        self.reconcile_at(Instant::now())
    }

    fn reconcile_at(&self, now: Instant) -> usize {
        let active = self.routable_active();
        let mut inner = self.lock();
        // A redeemer who changed pools starts fresh: forget which of the
        // old ones were down.
        for r in &active {
            if inner.pools_rev.get(&r.id).copied().unwrap_or(0) != r.pools_rev {
                inner.pools_rev.insert(r.id, r.pools_rev);
                inner.pool_down.retain(|(id, _), _| *id != r.id);
                inner.pool_why.retain(|(id, _), _| *id != r.id);
            }
        }
        inner.track_unserved(&active, now);
        // Priming that found no small rig in time is given up.
        let unprimed: Vec<RedemptionId> = active
            .iter()
            .filter(|r| {
                r.prime
                    .as_ref()
                    .is_some_and(|p| p.trial.is_none() && p.proven.is_none())
            })
            .filter(|r| {
                inner
                    .unserved_since
                    .get(&r.id)
                    .is_some_and(|t| now.saturating_duration_since(*t) >= PRIME_WAIT)
            })
            .map(|r| r.id)
            .collect();
        if !unprimed.is_empty() {
            drop(inner);
            for id in &unprimed {
                if self.ledger.drop_prime(id) {
                    tracing::warn!(redemption = %id, "no rig small enough to prime its new pool key: priming given up");
                }
            }
            return self.reconcile_at(now);
        }
        inner.track_turns(&active, now);
        // Place the slowest rigs first, so a small order runs on small
        // rigs (less overshoot) and big rigs stay free for big orders;
        // rigs without an estimate go last, oldest connection first.
        let mut ids: Vec<(ConnectionId, Option<f64>)> = inner
            .conns
            .iter()
            .map(|(c, b)| (*c, b.rate.rate(now)))
            .collect();
        ids.sort_by(|a, b| match (a.1, b.1) {
            (Some(x), Some(y)) => x.total_cmp(&y).then(a.0.cmp(&b.0)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.0.cmp(&b.0),
        });
        let mut signalled = 0;
        // Starving orders a rig was taken for this pass (see
        // [`rescue`]), so one pass sends each just one rig.
        let mut rescued: std::collections::HashSet<RedemptionId> = Default::default();
        for (conn, _) in ids {
            // Set when this rig is an order's only one, handed on.
            let mut turned: Option<Option<String>> = None;
            let target = {
                let b = &inner.conns[&conn];
                if b.pending.is_some() || *b.signal.borrow() == Signal::Kick {
                    continue;
                }
                let mine = b.serves.filter(&active);
                match &b.route {
                    Route::Redemption { id, pool, .. } => {
                        if let Some(r) = mine.iter().find(|r| r.id == *id) {
                            // An order starved of rigs takes this one if
                            // its own order keeps another.
                            if let Some(to) = rebalance(&mine, &inner, conn, r, now, &rescued) {
                                if let Some(sid) = to.redemption_id() {
                                    rescued.insert(sid);
                                }
                                let lone = inner
                                    .conns
                                    .values()
                                    .filter(|b| b.effective().redemption_id() == Some(r.id))
                                    .count()
                                    == 1;
                                if lone {
                                    turned = Some(r.supplier.clone());
                                }
                                to
                            } else {
                                // Still open: stay unless its pool went down
                                // (move to the next one) or an earlier pool is
                                // back (try it again, in place only).
                                match redemption_route(r, &inner, now) {
                                    Some(best) => {
                                        let to = best.redemption_pool().map_or(0, |(_, p)| p);
                                        if best == b.route {
                                            continue;
                                        }
                                        // Same pool slot but a new pool behind
                                        // it (the redeemer changed pools): go.
                                        if to != *pool {
                                            if to < *pool && self.mode != SwitchMode::Seamless {
                                                continue;
                                            }
                                            if to > *pool && !inner.is_down(*id, *pool, now) {
                                                continue;
                                            }
                                        }
                                        best
                                    }
                                    // Every pool of it is down.
                                    None => pick_route(&mine, &inner, Some(conn), now, &b.idle),
                                }
                            }
                        } else if b.holding() {
                            b.idle.clone()
                        } else {
                            pick_route(&mine, &inner, Some(conn), now, &b.idle)
                        }
                    }
                    Route::Default { .. } | Route::Home { .. } => {
                        // The operator changed the default pool or its
                        // account: idle rigs on the old one move.
                        let stale = matches!(
                            (&b.route, &b.idle),
                            (Route::Default { .. }, Route::Default { .. })
                        ) && b.route != b.idle;
                        let t = if mine.is_empty() || b.holding() {
                            b.idle.clone()
                        } else {
                            pick_route(&mine, &inner, Some(conn), now, &b.idle)
                        };
                        // No order to fill, or every order is capped: stay
                        // where it idles.
                        if t.redemption_id().is_none() && !stale {
                            continue;
                        }
                        t
                    }
                }
            };
            if let Some(m) = turned {
                let v = inner.last_turn.entry(m).or_default();
                v.retain(|t| now.saturating_duration_since(*t) < SLOW_START_TURN);
                v.push(now);
            }
            let b = inner.conns.get_mut(&conn).expect("listed above");
            let from = b.route.redemption_id().map(|i| i.to_string());
            match self.mode {
                SwitchMode::Reconnect => {
                    let _ = b.signal.send(Signal::Kick);
                    tracing::info!(%conn, ?from, "kicking connection to re-route");
                }
                SwitchMode::Seamless => {
                    let to = target.redemption_id().map(|i| i.to_string());
                    tracing::info!(%conn, ?from, ?to, upstream = target.upstream(), "switching connection to new route");
                    b.pending = Some(target.clone());
                    let _ = b.signal.send(Signal::Switch(target));
                }
            }
            signalled += 1;
        }
        // Tell the ledger which pool each redemption's rigs are on (the
        // earliest one if they are split), for status pages.
        let mut serving: HashMap<RedemptionId, usize> = HashMap::new();
        for b in inner.conns.values() {
            if let Some((id, pool)) = b.route.redemption_pool() {
                let e = serving.entry(id).or_insert(pool);
                *e = (*e).min(pool);
            }
        }
        inner.pool_down.retain(|(id, _), t| {
            active.iter().any(|r| r.id == *id) && now.saturating_duration_since(*t) < FALLBACK_HOLD
        });
        inner
            .pool_why
            .retain(|(id, _), _| active.iter().any(|r| r.id == *id));
        // Why the rigs left the pool just before the one they're on: the
        // latest earlier pool that failed.
        let why: HashMap<RedemptionId, String> = serving
            .iter()
            .filter_map(|(id, s)| {
                (0..*s)
                    .rev()
                    .find_map(|p| inner.pool_why.get(&(*id, p)))
                    .map(|w| (*id, w.clone()))
            })
            .collect();
        drop(inner);
        self.ledger.set_serving_pools(serving);
        self.ledger.set_pool_faults(why);
        signalled
    }

    /// Call [`Router::reconcile`] every `every`, and right away whenever
    /// `completions` (the share crediter's completion signal) fires, until
    /// the task is dropped. Polling catches newly opened redemptions; the
    /// signal releases a filled redemption's miners without waiting a tick.
    pub async fn run_reconciler(
        self: Arc<Self>,
        every: Duration,
        mut completions: Option<broadcast::Receiver<RedemptionId>>,
    ) {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            match completions.as_mut() {
                Some(rx) => tokio::select! {
                    _ = tick.tick() => {},
                    r = rx.recv() => {
                        if let Err(broadcast::error::RecvError::Closed) = r {
                            completions = None;
                        }
                    }
                },
                None => {
                    tick.tick().await;
                }
            }
            self.reconcile();
        }
    }

    /// Active redemptions with at least one pool the proxy can dial,
    /// oldest first. Paused ones get no hashrate until resumed.
    fn routable_active(&self) -> Vec<Redemption> {
        self.ledger
            .active()
            .into_iter()
            .filter(|r| !r.is_paused())
            .filter(|r| {
                let ok = r
                    .pools()
                    .iter()
                    .any(|p| upstream_for_pool_url(&p.pool_url).is_some());
                if !ok {
                    tracing::warn!(redemption = %r.id, pool_url = %r.pool_url, "redemption pool URL not routable (needs stratum+tcp:// or stratum+ssl:// with a port); skipping");
                }
                ok
            })
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Which redemption a connection's shares belong to: the one it was
/// routed to (fixed for the connection's life), or none on the default
/// pool, including after a fallback.
impl RedemptionBinding for Router {
    fn current(&self, conn: ConnectionId) -> Option<RedemptionId> {
        self.lock()
            .conns
            .get(&conn)
            .and_then(|b| b.route.redemption_id())
    }

    fn observe_share(&self, conn: ConnectionId, difficulty: f64, bound_to: Option<RedemptionId>) {
        Router::observe_share(self, conn, difficulty, bound_to);
    }

    fn hashrate_of(&self, conn: ConnectionId) -> Option<f64> {
        Router::hashrate_of(self, conn)
    }

    fn miner_of(&self, conn: ConnectionId) -> Option<String> {
        self.lock()
            .conns
            .get(&conn)
            .and_then(|b| b.supplier.clone())
    }
}

impl Inner {
    fn mark_down(&mut self, id: RedemptionId, pool: usize, now: Instant, why: &str) {
        self.pool_down.insert((id, pool), now);
        self.pool_why.insert((id, pool), why.to_string());
    }

    fn is_down(&self, id: RedemptionId, pool: usize, now: Instant) -> bool {
        self.pool_down
            .get(&(id, pool))
            .is_some_and(|t| now.saturating_duration_since(*t) < FALLBACK_HOLD)
    }

    /// Bring [`Inner::deficit`] and [`Inner::on_since`] up to date.
    fn track_turns(&mut self, active: &[Redemption], now: Instant) {
        let mut on: HashMap<ConnectionId, RedemptionId> = HashMap::new();
        for (c, b) in &self.conns {
            if let Some(id) = b.effective().redemption_id() {
                on.insert(*c, id);
            }
        }
        self.on_since.retain(|c, (id, _)| on.get(c) == Some(id));
        for (c, id) in on {
            self.on_since.entry(c).or_insert((id, now));
        }
        let dt = self.deficit_at.map_or(0.0, |t| {
            now.saturating_duration_since(t).min(TURN).as_secs_f64()
        });
        self.deficit_at = Some(now);
        let mut mints: Vec<Option<String>> = active.iter().map(|r| r.supplier.clone()).collect();
        mints.sort();
        mints.dedup();
        let mut add: Vec<(RedemptionId, f64, f64, f64)> = Vec::new();
        let mut rates: Vec<(RedemptionId, f64)> = Vec::new();
        for m in mints {
            let group: Vec<Redemption> =
                active.iter().filter(|r| r.supplier == m).cloned().collect();
            let t = targets(&group, self, false, now);
            let load = loads(self, now);
            for r in &group {
                let owed = t.get(&r.id).copied().unwrap_or(0.0);
                let got = load.get(&r.id).map_or(0.0, |l| l.1);
                // Ahead by at most a turn: work an order got while nobody
                // else wanted the rig isn't held against it later.
                let ahead = owed * TURN.as_secs_f64();
                add.push((r.id, (owed - got) * dt, ahead, r.target_hashes as f64));
                rates.push((r.id, owed));
            }
        }
        self.target_rate = rates.into_iter().collect();
        self.deficit
            .retain(|id, _| active.iter().any(|r| r.id == *id));
        for (id, d, ahead, cap) in add {
            let e = self.deficit.entry(id).or_insert(0.0);
            *e = (*e + d).clamp(-ahead.min(cap), cap);
        }
    }

    /// How long a rig stays on its order before taking turns: [`TURN`],
    /// or [`SLOW_START_TURN`] on a pool that ignored the starting
    /// difficulty, or for a rig that can only move by reconnecting.
    fn turn_of(&self, conn: ConnectionId) -> Duration {
        let Some(b) = self.conns.get(&conn) else {
            return TURN;
        };
        let slow = b.moves_by_reconnect
            || b.effective()
                .redemption_pool()
                .is_some_and(|k| self.slow_start.contains_key(&k));
        if slow {
            SLOW_START_TURN
        } else {
            TURN
        }
    }

    /// How far order `id` is behind its share, in seconds at its target
    /// rate (see [`Inner::deficit`]): a small order and a big one a minute
    /// behind schedule count the same.
    fn behind(&self, id: RedemptionId) -> f64 {
        let d = self.deficit.get(&id).copied().unwrap_or(0.0);
        match self.target_rate.get(&id) {
            Some(r) if *r > 0.0 => d / r,
            _ => 0.0,
        }
    }

    /// Keep [`Inner::unserved_since`] in step with `active`: start the
    /// clock for an order that has no rig heading to it, stop it once one
    /// is, forget orders that are gone.
    fn track_unserved(&mut self, active: &[Redemption], now: Instant) {
        let served: std::collections::HashSet<RedemptionId> = self
            .conns
            .values()
            .filter_map(|b| b.effective().redemption_id())
            .collect();
        self.unserved_since
            .retain(|id, _| active.iter().any(|r| r.id == *id) && !served.contains(id));
        for r in active {
            if !served.contains(&r.id) {
                self.unserved_since.entry(r.id).or_insert(now);
            }
        }
    }
}

/// Where a rig already filling order `current` should go instead, if
/// anywhere. `current` keeps its fastest rig and at least one rig; else
/// the rig goes to the oldest order with no rig that has waited
/// [`STARVE_AFTER`] (the queue), or to the order it brings closest to
/// its target (see [`targets`]) when the move cuts the two orders' total
/// distance from their targets by more than [`MOVE_GAIN`] of the rig's
/// rate. Rigs are offered slowest first, so the slowest spare moves.
/// `skip` lists orders already sent a rig this pass.
fn rebalance(
    active: &[Redemption],
    inner: &Inner,
    conn: ConnectionId,
    current: &Redemption,
    now: Instant,
    skip: &std::collections::HashSet<RedemptionId>,
) -> Option<Route> {
    // A key in its gate keeps its rigs: a gap past the gate starts the
    // pool's clock (and the mine's cost) again.
    if current
        .prime
        .as_ref()
        .is_some_and(|p| p.gate_started_ms().is_some())
    {
        return None;
    }
    // Rigs heading to each order and their summed rate, in one pass.
    let load = loads(inner, now);
    let heading_to = |id: RedemptionId| load.get(&id).map_or(0, |l| l.0);
    let open = |r: &&Redemption| r.id != current.id && !skip.contains(&r.id);
    // Waiting orders with a pool to go to, furthest behind first, oldest
    // on a tie.
    let waiting = || {
        let mut w: Vec<(&Redemption, Route)> = active
            .iter()
            .filter(open)
            .filter(|r| heading_to(r.id) == 0)
            .filter_map(|r| Some((r, redemption_route(r, inner, now)?)))
            .filter(|(r, route)| fits_prime(r, route, inner, conn, now))
            .collect();
        w.sort_by(|x, y| inner.behind(y.0.id).total_cmp(&inner.behind(x.0.id)));
        w
    };
    if heading_to(current.id) < 2 {
        // Its only rig: hand it on once it has had its turn, to the
        // waiting order furthest behind schedule, if that one is further
        // behind by over half a turn. Then two orders of a size swap
        // every turn, and a small order beside a big one gets a turn
        // about as often as its share.
        let stint = inner
            .on_since
            .get(&conn)
            .map_or(Duration::ZERO, |(_, t)| now.saturating_duration_since(*t));
        let turn = inner.turn_of(conn);
        if stint < turn {
            return None;
        }
        // Per mint, no more hand-overs in a turn than there are orders
        // waiting, each from the served order furthest ahead of its
        // share: they go round in order (one move a turn for one waiting
        // order), not several rigs onto one order's turn.
        let waiting_now = active.iter().filter(|r| heading_to(r.id) == 0).count();
        let recent = inner.last_turn.get(&current.supplier).map_or(0, |v| {
            v.iter()
                .filter(|t| now.saturating_duration_since(**t) < turn)
                .count()
        });
        if recent >= waiting_now {
            return None;
        }
        let ahead = active
            .iter()
            .filter(|r| heading_to(r.id) > 0)
            .map(|r| inner.behind(r.id))
            .fold(f64::INFINITY, f64::min);
        if inner.behind(current.id) > ahead {
            return None;
        }
        let lead = turn.as_secs_f64() / 2.0;
        return waiting()
            .into_iter()
            .next()
            .filter(|(r, _)| inner.behind(r.id) - inner.behind(current.id) > lead)
            .map(|(_, route)| route);
    }
    if fastest_on(inner, current.id, now) == Some(conn) {
        return None;
    }
    // The queue: an order with no rig past STARVE_AFTER.
    let queued = waiting()
        .into_iter()
        .find(|(r, _)| {
            inner
                .unserved_since
                .get(&r.id)
                .is_some_and(|t| now.saturating_duration_since(*t) >= STARVE_AFTER)
        })
        .map(|(_, route)| route);
    if queued.is_some() {
        return queued;
    }
    let h = inner.conns.get(&conn)?.rate.rate(now)?;
    let target = targets(active, inner, false, now);
    let t = |id: &RedemptionId| target.get(id).copied().unwrap_or(0.0);
    let a = |id: RedemptionId| load.get(&id).map_or(0.0, |l| l.1);
    let (tj, aj) = (t(&current.id), a(current.id));
    let give = (aj - h - tj).abs() - (aj - tj).abs();
    active
        .iter()
        .filter(open)
        // An order with no rig waits its turn in the queue above.
        .filter(|r| heading_to(r.id) > 0)
        .filter_map(|r| {
            let (ti, ai) = (t(&r.id), a(r.id));
            let gain = give + (ai + h - ti).abs() - (ai - ti).abs();
            (gain < -MOVE_GAIN * h).then_some((r, gain))
        })
        .filter(|(r, _)| {
            redemption_route(r, inner, now).is_some_and(|to| fits_prime(r, &to, inner, conn, now))
        })
        .min_by(|x, y| x.1.total_cmp(&y.1))
        .and_then(|(r, _)| redemption_route(r, inner, now))
}

/// Per order: rigs heading to it and their summed rate.
fn loads(inner: &Inner, now: Instant) -> HashMap<RedemptionId, (usize, f64)> {
    let mut out: HashMap<RedemptionId, (usize, f64)> = HashMap::new();
    for b in inner.conns.values() {
        if let Some(id) = b.effective().redemption_id() {
            let e = out.entry(id).or_default();
            e.0 += 1;
            e.1 += b.rate.rate(now).unwrap_or(0.0);
        }
    }
    out
}

/// Each open order's share of the hashrate of the rigs that fill its
/// mint's orders: in proportion to its size (hashes redeemed in all), so
/// every order moves the same share of itself per second; none above the
/// rate that would finish it within [`TARGET_RUN`] or its redeemer's rate
/// cap, the rest going to the others. `active` holds one mint's orders;
/// those with no pool to dial get none. `newcomer` counts one more rig,
/// not yet connected.
fn targets(
    active: &[Redemption],
    inner: &Inner,
    newcomer: bool,
    now: Instant,
) -> HashMap<RedemptionId, f64> {
    let Some(first) = active.first() else {
        return HashMap::new();
    };
    let mint = Some(first.supplier.clone());
    let rates: Vec<Option<f64>> = inner
        .conns
        .values()
        .filter(|b| b.serves.mint() == mint)
        .map(|b| b.rate.rate(now))
        .chain(newcomer.then_some(None))
        .collect();
    let known: Vec<f64> = rates.iter().flatten().copied().collect();
    // A rig without a rate yet counts at the others' average; with none
    // rated, every order may take up to its cap.
    let total = if known.is_empty() {
        f64::INFINITY
    } else {
        let sum: f64 = known.iter().sum();
        sum + (rates.len() - known.len()) as f64 * sum / known.len() as f64
    };
    let run = TARGET_RUN.as_secs_f64();
    let items: Vec<(RedemptionId, f64, f64)> = active
        .iter()
        .filter(|r| redemption_route(r, inner, now).is_some())
        .map(|r| {
            let remaining = r.target_hashes.saturating_sub(r.accumulated_hashes) as f64;
            let mut cap = remaining / run;
            if let Some(c) = inner.rate_caps.get(&r.id) {
                cap = cap.min(*c);
            }
            if let Some(c) = redemption_route(r, inner, now).and_then(|to| prime_cap(r, &to)) {
                cap = cap.min(c);
            }
            (r.id, r.target_hashes as f64, cap.max(0.0))
        })
        .collect();
    proportional_split(total, &items)
}

/// Split `total` over `(id, weight, cap)` in proportion to weight, none
/// above its cap; what a capped item can't take goes to the others.
pub fn proportional_split(
    total: f64,
    items: &[(RedemptionId, f64, f64)],
) -> HashMap<RedemptionId, f64> {
    let mut out = HashMap::new();
    let mut left = total.max(0.0);
    let mut open: Vec<&(RedemptionId, f64, f64)> = items.iter().collect();
    while !open.is_empty() {
        let w: f64 = open.iter().map(|x| x.1).sum();
        if w <= 0.0 {
            break;
        }
        let capped: Vec<_> = open
            .iter()
            .filter(|x| left * x.1 / w >= x.2)
            .copied()
            .collect();
        if capped.is_empty() {
            for x in &open {
                out.insert(x.0, left * x.1 / w);
            }
            break;
        }
        for x in capped {
            out.insert(x.0, x.2);
            left = (left - x.2).max(0.0);
        }
        open.retain(|x| !out.contains_key(&x.0));
    }
    for x in items {
        out.entry(x.0).or_insert(0.0);
    }
    out
}

/// The fastest rig heading to order `id`: highest measured rate, rigs
/// without one after those with one, then the oldest connection (the
/// order [`Router::reconcile_at`] places rigs in).
fn fastest_on(inner: &Inner, id: RedemptionId, now: Instant) -> Option<ConnectionId> {
    inner
        .conns
        .iter()
        .filter(|(_, b)| b.effective().redemption_id() == Some(id))
        .map(|(c, b)| (*c, b.rate.rate(now)))
        .min_by(|a, b| match (a.1, b.1) {
            (Some(x), Some(y)) => y.total_cmp(&x).then(a.0.cmp(&b.0)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.0.cmp(&b.0),
        })
        .map(|(c, _)| c)
}

/// When a mint's open orders should start getting hashrate: an estimate
/// from the rigs' measured rates and the rules in the module docs. An
/// order with no rig waits in line, oldest first: it takes a free rig at
/// once, a spare (from an order with two or more) after [`STARVE_AFTER`],
/// else the rigs of the order that finishes first. It ignores how moving
/// spares slows their orders.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RigQueue {
    /// Rigs that fill this mint's orders.
    pub rigs: usize,
    /// Per open (unpaused) order.
    pub orders: HashMap<RedemptionId, OrderStart>,
    /// Seconds until a redemption opened now would get its first rig:
    /// 0 when a rig is free; `None` when there is no estimate (no rigs,
    /// or none with a measured rate).
    pub new_order_start_s: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrderStart {
    /// Rigs on (or switching to) the order now.
    pub rigs: usize,
    /// Seconds until its first rig: 0 while it has one; `None` when
    /// there is no estimate (no rigs, none rated, or every pool of it is
    /// down).
    pub start_s: Option<f64>,
    /// Seconds until it should be filled under the router's rules, with
    /// the other open orders (see [`crate::eta`]); `None` without an
    /// estimate.
    pub finish_s: Option<f64>,
}

/// An open order as [`estimate_starts`] sees it, oldest first.
struct QueuedOrder {
    id: RedemptionId,
    /// Hashes still owed.
    remaining: f64,
    /// How long it has had no rig (zero while it has one).
    waited: Duration,
    /// Has a pool the proxy can dial and that is not marked down.
    routable: bool,
}

/// A rig of the mint as [`estimate_starts`] sees it.
struct Rig {
    /// The order it is on (or heading to).
    on: Option<RedemptionId>,
    /// Hashrate estimate, H/s.
    rate: Option<f64>,
    /// How long it has been on that order.
    stint: Duration,
    /// How long it stays before taking turns (see [`Inner::turn_of`]).
    turn: Duration,
}

/// One mint's open orders (`active`, oldest first) and rigs as
/// [`crate::eta::finish_times`] takes them, with when its lone rigs were
/// last handed on (seconds from now, negative). A rig with no rate yet
/// counts at the others' average.
fn sim_input(
    active: &[Redemption],
    inner: &Inner,
    serves: &dyn Fn(&Binding) -> bool,
    now: Instant,
) -> (Vec<crate::eta::SimOrder>, Vec<crate::eta::SimRig>, Vec<f64>) {
    let orders = active
        .iter()
        .map(|r| crate::eta::SimOrder {
            size: r.target_hashes as f64,
            remaining: r.target_hashes.saturating_sub(r.accumulated_hashes) as f64,
            rate_cap: {
                let prime = redemption_route(r, inner, now).and_then(|to| prime_cap(r, &to));
                match (inner.rate_caps.get(&r.id).copied(), prime) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
            },
            deficit: inner.deficit.get(&r.id).copied().unwrap_or(0.0),
            waited: inner
                .unserved_since
                .get(&r.id)
                .map(|t| now.saturating_duration_since(*t).as_secs_f64())
                .unwrap_or_default(),
            routable: redemption_route(r, inner, now).is_some(),
        })
        .collect();
    let mine: Vec<(&ConnectionId, &Binding)> =
        inner.conns.iter().filter(|(_, b)| serves(b)).collect();
    let rated: Vec<f64> = mine
        .iter()
        .filter_map(|(_, b)| b.rate.rate(now))
        .filter(|h| *h > 0.0)
        .collect();
    let avg = if rated.is_empty() {
        0.0
    } else {
        rated.iter().sum::<f64>() / rated.len() as f64
    };
    let rigs = mine
        .iter()
        .map(|(c, b)| crate::eta::SimRig {
            on: b
                .effective()
                .redemption_id()
                .and_then(|id| active.iter().position(|r| r.id == id)),
            rate: b.rate.rate(now).filter(|h| *h > 0.0).unwrap_or(avg),
            stint: inner.on_since.get(*c).map_or(0.0, |(_, t)| {
                now.saturating_duration_since(*t).as_secs_f64()
            }),
            turn: inner.turn_of(**c).as_secs_f64(),
        })
        .collect();
    let mint = active.first().map(|r| r.supplier.clone());
    let turns = mint
        .and_then(|m| inner.last_turn.get(&m))
        .map(|v| {
            v.iter()
                .map(|t| -now.saturating_duration_since(*t).as_secs_f64())
                .collect()
        })
        .unwrap_or_default();
    (orders, rigs, turns)
}

/// Hand rigs to waiting orders in line.
fn estimate_starts(orders: &[QueuedOrder], rigs: &[Rig]) -> RigQueue {
    let mut out = RigQueue {
        rigs: rigs.len(),
        ..Default::default()
    };
    // A rig with no estimate yet counts at the others' average.
    let rated: Vec<f64> = rigs
        .iter()
        .filter_map(|r| r.rate)
        .filter(|h| *h > 0.0)
        .collect();
    if rated.is_empty() {
        for o in orders {
            let n = rigs.iter().filter(|r| r.on == Some(o.id)).count();
            out.orders.insert(
                o.id,
                OrderStart {
                    rigs: n,
                    start_s: (n > 0).then_some(0.0),
                    finish_s: None,
                },
            );
        }
        return out;
    }
    let avg = rated.iter().sum::<f64>() / rated.len() as f64;
    let rate_of = |h: Option<f64>| h.filter(|h| *h > 0.0).unwrap_or(avg);
    let on_open = |id: RedemptionId| orders.iter().any(|o| o.id == id);
    let mut free = rigs
        .iter()
        .filter(|r| r.on.is_none_or(|id| !on_open(id)))
        .count();
    let mut spare = 0;
    // (seconds until it frees up, rigs it frees, its turn if it takes
    // turns).
    let mut frees: Vec<(f64, usize, Option<f64>)> = Vec::new();
    for o in orders {
        let mine: Vec<&Rig> = rigs.iter().filter(|r| r.on == Some(o.id)).collect();
        let on: Vec<f64> = mine.iter().map(|r| rate_of(r.rate)).collect();
        out.orders.insert(
            o.id,
            OrderStart {
                rigs: on.len(),
                start_s: (!on.is_empty()).then_some(0.0),
                finish_s: None,
            },
        );
        if !on.is_empty() {
            spare += on.len() - 1;
            let done = o.remaining / on.iter().sum::<f64>();
            if mine.len() == 1 {
                // Its only rig takes turns: it moves once its turn is up.
                let turn = mine[0].turn.as_secs_f64();
                let up = (turn - mine[0].stint.as_secs_f64()).max(0.0);
                frees.push((done.min(up), 1, (up < done).then_some(turn)));
            } else {
                frees.push((done, on.len(), None));
            }
        }
    }
    let starve = STARVE_AFTER.as_secs_f64();
    let mut next = |waited: f64| -> Option<f64> {
        if free > 0 {
            free -= 1;
            return Some(0.0);
        }
        if spare > 0 {
            spare -= 1;
            return Some((starve - waited).max(0.0));
        }
        let f = frees
            .iter_mut()
            .filter(|f| f.1 > 0)
            .min_by(|a, b| a.0.total_cmp(&b.0))?;
        let at = f.0;
        if let Some(turn) = f.2 {
            // A rig taking turns comes round again a turn later.
            f.0 += turn;
        } else {
            f.1 -= 1;
        }
        Some(at)
    };
    for o in orders {
        if out.orders[&o.id].rigs > 0 {
            continue;
        }
        let start = if o.routable {
            next(o.waited.as_secs_f64())
        } else {
            None
        };
        if let Some(e) = out.orders.get_mut(&o.id) {
            e.start_s = start;
        }
    }
    out.new_order_start_s = next(0.0);
    out
}

/// The route to `r`'s first pool that the proxy can dial and that is not
/// marked down, or `None` if every one is.
/// The cap a primed key puts on `r` while its rigs go to `route`: only
/// work sent to the key being primed is held to it.
fn prime_cap(r: &Redemption, route: &Route) -> Option<f64> {
    let prime = r.prime.as_ref()?;
    let (_, pool) = route.redemption_pool()?;
    let p = r.pools().into_iter().nth(pool)?;
    prime
        .covers(&p.pool_url, &p.worker_name)
        .then(|| prime.cap_hps())
}

/// Whether rig `conn` may join order `r` on `route` under its primed
/// key's cap (always, when it has none).
fn fits_prime(
    r: &Redemption,
    route: &Route,
    inner: &Inner,
    conn: ConnectionId,
    now: Instant,
) -> bool {
    let Some(cap) = prime_cap(r, route) else {
        return true;
    };
    let Some(h) = inner.conns.get(&conn).and_then(|b| b.rate.rate(now)) else {
        return false;
    };
    let assigned: f64 = inner
        .conns
        .iter()
        .filter(|(c, b)| **c != conn && b.effective().redemption_id() == Some(r.id))
        .map(|(_, b)| b.rate.rate(now).unwrap_or(0.0))
        .sum();
    assigned + h <= cap
}

fn redemption_route(r: &Redemption, inner: &Inner, now: Instant) -> Option<Route> {
    r.pools().into_iter().enumerate().find_map(|(pool, p)| {
        if inner.is_down(r.id, pool, now) {
            return None;
        }
        let upstream = upstream_for_pool_url(&p.pool_url)?;
        Some(Route::Redemption {
            id: r.id,
            pool,
            upstream,
            worker_password: p.authorize_password().to_string(),
            worker_name: delivery_worker(
                &p.worker_name,
                inner.hosts.host_for(r.supplier.as_deref()).as_deref(),
            ),
        })
    })
}

/// The default pool route for a rig that `serves`: only the operator's
/// own rigs take the operator's account; a supplier's rig, or one that
/// fills no orders, keeps its own user.
fn default_route(pool: &DefaultPool, serves: &Serves) -> Route {
    Route::Default {
        upstream: pool.upstream.clone(),
        account: pool.account.clone().filter(|_| *serves == Serves::Operator),
    }
}

/// Choose a route for connection `placing` (or a brand new one when
/// `None`) over the active redemptions, oldest first. See the module docs
/// for the rules; `idle` (the connection's home pool or the default pool)
/// when nothing is active or every order has its share.
fn pick_route(
    active: &[Redemption],
    inner: &Inner,
    placing: Option<ConnectionId>,
    now: Instant,
    idle: &Route,
) -> Route {
    let rig = placing
        .and_then(|c| inner.conns.get(&c))
        .and_then(|b| b.rate.rate(now));
    // A rig not yet connected (`placing` is None) counts in the total too.
    let target = targets(active, inner, placing.is_none(), now);
    let mut loads = loads(inner, now);
    // Leave out the rig being placed.
    if let Some(b) = placing.and_then(|c| inner.conns.get(&c)) {
        if let Some(l) = b
            .effective()
            .redemption_id()
            .and_then(|id| loads.get_mut(&id))
        {
            l.0 -= 1;
            l.1 -= b.rate.rate(now).unwrap_or(0.0);
        }
    }
    let best = active
        .iter()
        .enumerate()
        .filter_map(|(age, r)| Some((age, r, redemption_route(r, inner, now)?)))
        .filter_map(|(age, r, route)| {
            let (load, given) = loads.get(&r.id).copied().unwrap_or((0, 0.0));
            let room = target.get(&r.id).copied().unwrap_or(0.0) - given;
            // Under a redeemer's rate cap a rig must fit, unless the
            // order has none yet. A primed key's cap holds even then: a
            // rig too big (or not yet measured) would cost the mine more
            // than priming should, or send work its pool doesn't pay.
            let prime = prime_cap(r, &route);
            let fits = match (inner.rate_caps.contains_key(&r.id) || prime.is_some(), rig) {
                (true, Some(h)) => (load == 0 && prime.is_none_or(|c| h <= c)) || h <= room,
                (true, None) => prime.is_none(),
                _ => true,
            };
            // An order with no rig takes one (the line: furthest behind
            // its share first, then oldest);
            // else the order furthest below its share, then the one with
            // fewest rigs, then the oldest.
            ((load == 0 || room > 0.0) && fits).then_some((
                load > 0,
                -room,
                age,
                route,
                load,
                -inner.behind(r.id),
            ))
        })
        .min_by(|a, b| match (a.0, b.0) {
            (false, false) => a.5.total_cmp(&b.5).then(a.2.cmp(&b.2)),
            (false, true) => std::cmp::Ordering::Less,
            (true, false) => std::cmp::Ordering::Greater,
            (true, true) => a.1.total_cmp(&b.1).then((a.4, a.2).cmp(&(b.4, b.2))),
        });
    best.map(|b| b.3).unwrap_or_else(|| idle.clone())
}

/// One supplier as [`Router::suppliers`] reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct SupplierView {
    /// Supplier key (see [`crate::home::MinerIdentity::supplier`]).
    pub supplier: String,
    /// Live connections.
    pub connections: usize,
    /// Summed hashrate estimate of those connections, hashes per second.
    pub hashrate: f64,
    /// Home pool, if a live connection has one.
    pub home_upstream: Option<String>,
    /// Work delivered to redemptions, in hashes.
    pub delivered_hashes: f64,
    /// A live connection proved it is this registered supplier (`pw=`).
    pub verified: bool,
}

#[cfg(test)]
mod tests {

    #[test]
    fn only_redeemers_pools_are_limited_to_public_addresses() {
        use crate::upstream::Reach;
        let r = Router::new("pool:1", Arc::new(RedemptionLedger::new()));
        let redemption = Route::Redemption {
            id: RedemptionId::from_bytes([7; 16]),
            pool: 0,
            upstream: "10.0.0.5:3333".into(),
            worker_name: "w".into(),
            worker_password: "x".into(),
        };
        let default = Route::Default {
            upstream: "10.0.0.6:3333".into(),
            account: None,
        };
        assert_eq!(r.reach_for(&redemption), Reach::PublicOnly);
        assert_eq!(r.reach_for(&default), Reach::Any);
        let r = r.with_private_pools(true);
        assert_eq!(r.reach_for(&redemption), Reach::Any);
        let r = r.with_private_pools(false);
        assert_eq!(r.reach_for(&redemption), Reach::PublicOnly);
    }

    #[test]
    fn a_new_router_has_no_rigs_and_no_home_pools() {
        let r = Router::new("pool:1", Arc::new(RedemptionLedger::new()));
        assert!(r.home_config().allowed_hosts.is_empty());
        assert_eq!(r.down_since(None), None);
        let _ = r.rig_queue(None);
    }
    use super::*;

    fn rid(n: u8) -> RedemptionId {
        RedemptionId::from_bytes([n; 16])
    }

    fn open(ledger: &RedemptionLedger, n: u8, pool: &str, worker: &str) {
        ledger
            .open(Redemption::new(rid(n), 1, pool.into(), worker.into()))
            .unwrap();
    }

    #[test]
    fn rewrites_authorize_and_submit_only() {
        let auth = r#"{"id":2,"method":"mining.authorize","params":["miner.1","secret"]}"#;
        let out: Value =
            serde_json::from_str(&rewrite_worker(auth, "bob.rig", "x").unwrap()).unwrap();
        assert_eq!(out["params"][0], "bob.rig");
        assert_eq!(out["params"][1], "x");
        assert_eq!(out["id"], 2);

        let submit = r#"{"id":5,"method":"mining.submit","params":["miner.1","job1","00000000","60000000","deadbeef"]}"#;
        let out = rewrite_worker(submit, "bob.rig", "x").unwrap();
        assert!(out.ends_with('\n'));
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["params"][0], "bob.rig");
        assert_eq!(out["params"][1], "job1");

        let sub = r#"{"id":1,"method":"mining.subscribe","params":["cpuminer/1.0"]}"#;
        assert_eq!(rewrite_worker(sub, "bob.rig", "x"), None);
        assert_eq!(rewrite_worker("not json", "bob.rig", "x"), None);
    }

    #[test]
    fn default_route_never_rewrites() {
        let r = Route::Default {
            upstream: "pool:3333".into(),
            account: None,
        };
        let auth = r#"{"id":2,"method":"mining.authorize","params":["miner.1","x"]}"#;
        assert_eq!(r.rewrite_miner_line(auth), None);
        assert_eq!(r.redemption_id(), None);
    }

    #[test]
    fn pool_url_to_upstream() {
        assert_eq!(
            upstream_for_pool_url("stratum+tcp://pool.example:3333").as_deref(),
            Some("pool.example:3333")
        );
        assert_eq!(
            upstream_for_pool_url("stratum+ssl://pool.example:443").as_deref(),
            Some("tls://pool.example:443")
        );
        assert_eq!(upstream_for_pool_url("stratum+tcp://noport"), None);
        assert_eq!(upstream_for_pool_url("stratum+tcp://p:3333/key"), None);
    }

    #[test]
    fn idle_proxy_routes_to_default() {
        let router = Router::new("default:3333", Arc::new(RedemptionLedger::new()));
        let a = router.assign(ConnectionId::next());
        assert_eq!(
            a.route,
            Route::Default {
                upstream: "default:3333".into(),
                account: None
            }
        );
    }

    #[test]
    fn authorize_carries_the_redeemers_password() {
        let auth = r#"{"id":2,"method":"mining.authorize","params":["miner.1","secret"]}"#;
        let out: Value =
            serde_json::from_str(&rewrite_worker(auth, "bob.rig", "d=1024").unwrap()).unwrap();
        assert_eq!(out["params"], serde_json::json!(["bob.rig", "d=1024"]));
        // A miner that sent no password still authorizes with one.
        let bare = r#"{"id":3,"method":"mining.authorize","params":["miner.1"]}"#;
        let out: Value =
            serde_json::from_str(&rewrite_worker(bare, "bob.rig", "pw").unwrap()).unwrap();
        assert_eq!(out["params"], serde_json::json!(["bob.rig", "pw"]));
    }

    #[test]
    fn route_uses_the_redemption_password() {
        let ledger = Arc::new(RedemptionLedger::new());
        ledger
            .open(
                Redemption::new(rid(9), 1, "stratum+tcp://p:3333".into(), "w".into())
                    .with_password(Some("hunter2".into())),
            )
            .unwrap();
        let router = Router::new("default:3333", ledger);
        match router.assign(ConnectionId::next()).route {
            Route::Redemption {
                worker_password, ..
            } => assert_eq!(worker_password, "hunter2"),
            r => panic!("unexpected {r:?}"),
        }
    }

    #[test]
    fn active_redemption_takes_new_connections() {
        let ledger = Arc::new(RedemptionLedger::new());
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        let router = Router::new("default:3333", ledger);
        let a = router.assign(ConnectionId::next());
        assert_eq!(
            a.route,
            Route::Redemption {
                id: rid(1),
                pool: 0,
                upstream: "alice:3333".into(),
                worker_name: "alice.w".into(),
                worker_password: "x".into(),
            }
        );
    }

    #[test]
    fn concurrent_redemptions_spread_across_connections() {
        let ledger = Arc::new(RedemptionLedger::new());
        open(&ledger, 1, "stratum+tcp://alice:3333", "a");
        open(&ledger, 2, "stratum+tcp://bob:3333", "b");
        let router = Router::new("default:3333", ledger);
        let ids: Vec<_> = (0..4)
            .map(|_| {
                router
                    .assign(ConnectionId::next())
                    .route
                    .redemption_id()
                    .unwrap()
            })
            .collect();
        assert_eq!(ids, vec![rid(1), rid(2), rid(1), rid(2)]);
    }

    #[test]
    fn rigs_by_redemption_lists_each_orders_rigs() {
        let ledger = Arc::new(RedemptionLedger::new());
        open(&ledger, 1, "stratum+tcp://alice:3333", "a");
        open(&ledger, 2, "stratum+tcp://bob:3333", "b");
        let router = Router::new("default:3333", ledger);
        let one = serde_json::json!(["acct.rig1", "x"]);
        let two = serde_json::json!(["acct.rig2", "x"]);
        router.assign_with(ConnectionId::next(), Some(&one));
        router.assign_with(ConnectionId::next(), Some(&two));
        let by = router.rigs_by_redemption();
        assert_eq!(by[&rid(1)], vec![("acct.rig1".to_string(), None)]);
        assert_eq!(by[&rid(2)], vec![("acct.rig2".to_string(), None)]);
    }

    #[test]
    fn tls_pool_is_routed_over_tls() {
        let ledger = Arc::new(RedemptionLedger::new());
        open(&ledger, 1, "stratum+ssl://alice:443", "a");
        let router = Router::new("default:3333", ledger);
        let route = router.assign(ConnectionId::next()).route;
        assert_eq!(route.redemption_id(), Some(rid(1)));
        assert_eq!(route.upstream(), "tls://alice:443");
    }

    #[test]
    fn unroutable_pool_is_skipped() {
        let ledger = Arc::new(RedemptionLedger::new());
        open(&ledger, 1, "stratum+tcp://alice:3333/key", "a");
        let router = Router::new("default:3333", ledger);
        assert_eq!(
            router.assign(ConnectionId::next()).route.redemption_id(),
            None
        );
    }

    #[test]
    fn reconcile_kicks_default_when_redemption_opens_and_back_when_done() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router =
            Router::new("default:3333", ledger.clone()).with_switch_mode(SwitchMode::Reconnect);

        // Idle: miner on the default pool, nothing to kick.
        let a = router.assign(ConnectionId::next());
        assert_eq!(a.route.redemption_id(), None);
        assert_eq!(router.reconcile(), 0);

        // Melt opens a redemption: the default-pool connection is kicked
        // (once, not on every reconcile).
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        assert_eq!(router.reconcile(), 1);
        assert_eq!(*a.signal.borrow(), Signal::Kick);
        assert_eq!(router.reconcile(), 0);

        // Miner reconnects and lands on the redeemer's pool.
        router.release(a.conn);
        let b = router.assign(ConnectionId::next());
        assert_eq!(b.route.redemption_id(), Some(rid(1)));
        assert_eq!(router.reconcile(), 0);

        // Shares fill the redemption: kicked back to default.
        ledger.credit_share(&rid(1), 1e9).unwrap();
        assert_eq!(router.reconcile(), 1);
        assert_eq!(*b.signal.borrow(), Signal::Kick);
        router.release(b.conn);
        assert_eq!(
            router.assign(ConnectionId::next()).route.redemption_id(),
            None
        );
    }

    #[test]
    fn fallback_moves_connection_to_default() {
        let ledger = Arc::new(RedemptionLedger::new());
        open(&ledger, 1, "stratum+tcp://alice:3333", "a");
        let router = Router::new("default:3333", ledger);
        let a = router.assign(ConnectionId::next());
        assert_eq!(router.current(a.conn), Some(rid(1)));
        let r = router.fail_over(a.conn, "dial: refused");
        assert_eq!(router.current(a.conn), None);
        assert_eq!(r.redemption_id(), None);
        assert_eq!(router.route_of(a.conn), Some(r));
        // A fresh fallback is not kicked straight back onto the dead pool.
        assert_eq!(router.reconcile(), 0);
    }

    fn open_with_fallbacks(ledger: &RedemptionLedger, n: u8, pools: &[&str]) {
        let fallbacks = pools[1..]
            .iter()
            .enumerate()
            .map(|(i, p)| hashu_core::redemption::PoolTarget {
                pool_url: (*p).into(),
                worker_name: format!("w{}", i + 1),
                worker_password: None,
            })
            .collect();
        ledger
            .open(
                Redemption::new(rid(n), 1, pools[0].into(), "w0".into()).with_fallbacks(fallbacks),
            )
            .unwrap();
    }

    #[test]
    fn unreachable_primary_fails_over_to_the_next_pool() {
        let ledger = Arc::new(RedemptionLedger::new());
        open_with_fallbacks(
            &ledger,
            1,
            &[
                "stratum+tcp://main:3333",
                "stratum+tcp://backup:3333",
                "stratum+tcp://third:3333",
            ],
        );
        let router = Router::new("default:3333", ledger.clone());
        let a = router.assign(ConnectionId::next());
        assert_eq!(a.route.redemption_pool(), Some((rid(1), 0)));
        // Dial fails: next pool, with its own worker, same redemption.
        let r = router.fail_over(a.conn, "dial: refused");
        assert_eq!(r.redemption_pool(), Some((rid(1), 1)));
        assert_eq!(r.upstream(), "backup:3333");
        assert_eq!(r.credentials(), Some(("w1", "x")));
        assert_eq!(router.current(a.conn), Some(rid(1)));
        // A new rig skips the dead primary too.
        let b = router.assign(ConnectionId::next());
        assert_eq!(b.route.redemption_pool(), Some((rid(1), 1)));
        // Then the third pool, then the default pool.
        assert_eq!(
            router.fail_over(a.conn, "dial: refused").redemption_pool(),
            Some((rid(1), 2))
        );
        assert_eq!(
            router.fail_over(a.conn, "dial: refused").redemption_id(),
            None
        );
        assert_eq!(router.reconcile(), 1, "b moves off the dead backup");
    }

    #[test]
    fn a_failing_pool_moves_live_rigs_to_the_fallback_and_back() {
        let ledger = Arc::new(RedemptionLedger::new());
        open_with_fallbacks(
            &ledger,
            1,
            &["stratum+tcp://main:3333", "stratum+tcp://backup:3333"],
        );
        let router = Router::new("default:3333", ledger.clone());
        let a = router.assign(ConnectionId::next());
        let b = router.assign(ConnectionId::next());
        assert_eq!(router.reconcile(), 0);
        assert_eq!(ledger.serving_pool(&rid(1)), Some(0));

        // The primary starts rejecting a's work: both rigs move over.
        router.pool_failed(a.conn, &a.route, "rejects");
        assert_eq!(router.reconcile(), 2);
        for x in [&a, &b] {
            let t = switch_target(x);
            assert_eq!(t.redemption_pool(), Some((rid(1), 1)));
            router.switched(x.conn, t);
        }
        assert_eq!(router.reconcile(), 0);
        assert_eq!(ledger.serving_pool(&rid(1)), Some(1));
        // The status page can say why.
        assert_eq!(ledger.pool_fault(&rid(1)).as_deref(), Some("rejects"));
        // Shares on the fallback still fill the same redemption.
        assert_eq!(router.current(a.conn), Some(rid(1)));

        // Once the hold is over the primary is tried again.
        let later = Instant::now() + FALLBACK_HOLD + Duration::from_secs(1);
        assert_eq!(router.reconcile_at(later), 2);
        assert_eq!(switch_target(&a).redemption_pool(), Some((rid(1), 0)));
        // That probe fails: the rig stays on the fallback.
        router.switch_failed(a.conn, &switch_target(&a), "no job");
        assert_eq!(
            router.route_of(a.conn).unwrap().redemption_pool(),
            Some((rid(1), 1))
        );
        assert_eq!(router.current(a.conn), Some(rid(1)));
        // The latest failure is the one reported.
        router.reconcile_at(later);
        assert_eq!(ledger.pool_fault(&rid(1)).as_deref(), Some("no job"));
    }

    #[test]
    fn repeated_session_drops_name_the_drop_count() {
        let ledger = Arc::new(RedemptionLedger::new());
        open_with_fallbacks(
            &ledger,
            1,
            &["stratum+tcp://main:3333", "stratum+tcp://backup:3333"],
        );
        let router = Router::new("default:3333", ledger.clone());
        let a = router.assign(ConnectionId::next());
        let t0 = Instant::now();
        for i in 0..DROP_LIMIT as u64 {
            router.pool_dropped_at(
                a.conn,
                &a.route,
                "pool closed",
                t0 + DROP_DEBOUNCE * (i as u32 + 1),
            );
        }
        assert_eq!(router.reconcile(), 1);
        router.switched(a.conn, switch_target(&a));
        router.reconcile();
        assert_eq!(ledger.serving_pool(&rid(1)), Some(1));
        assert_eq!(
            ledger.pool_fault(&rid(1)).as_deref(),
            Some("closed the session 3 times (pool closed)")
        );
        // Back on the primary (after a pool change), nothing to explain.
        ledger.set_pool_faults(HashMap::new());
        assert_eq!(ledger.pool_fault(&rid(1)), None);
    }

    #[test]
    fn failed_switch_tries_the_fallback_next() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let a = router.assign(ConnectionId::next());
        open_with_fallbacks(
            &ledger,
            1,
            &["stratum+tcp://dead:3333", "stratum+tcp://backup:3333"],
        );
        assert_eq!(router.reconcile(), 1);
        let t = switch_target(&a);
        assert_eq!(t.redemption_pool(), Some((rid(1), 0)));
        router.switch_failed(a.conn, &t, "no job");
        // Not held on the default pool: the backup is tried right away.
        assert_eq!(router.reconcile(), 1);
        assert_eq!(switch_target(&a).redemption_pool(), Some((rid(1), 1)));
    }

    #[test]
    fn reconnect_mode_stays_on_the_fallback() {
        let ledger = Arc::new(RedemptionLedger::new());
        open_with_fallbacks(
            &ledger,
            1,
            &["stratum+tcp://main:3333", "stratum+tcp://backup:3333"],
        );
        let router =
            Router::new("default:3333", ledger.clone()).with_switch_mode(SwitchMode::Reconnect);
        let a = router.assign(ConnectionId::next());
        assert_eq!(
            router.fail_over(a.conn, "dial: refused").redemption_pool(),
            Some((rid(1), 1))
        );
        let later = Instant::now() + FALLBACK_HOLD + Duration::from_secs(1);
        // No kick just to probe the primary again.
        assert_eq!(router.reconcile_at(later), 0);
    }

    fn switch_target(a: &Assignment) -> Route {
        match &*a.signal.borrow() {
            Signal::Switch(r) => r.clone(),
            s => panic!("expected a switch, got {s:?}"),
        }
    }

    #[test]
    fn seamless_reconcile_switches_in_place() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        assert_eq!(router.switch_mode(), SwitchMode::Seamless);
        let a = router.assign(ConnectionId::next());

        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        assert_eq!(router.reconcile(), 1);
        let target = switch_target(&a);
        assert_eq!(target.redemption_id(), Some(rid(1)));
        // Mid-switch: not signalled again, and shares still go to default.
        assert_eq!(router.reconcile(), 0);
        assert_eq!(router.current(a.conn), None);

        router.switched(a.conn, target);
        assert_eq!(router.current(a.conn), Some(rid(1)));
        assert_eq!(*a.signal.borrow(), Signal::Stay);
        assert_eq!(router.reconcile(), 0);

        // Filled: switched back to the default pool, same connection.
        ledger.credit_share(&rid(1), 1e9).unwrap();
        assert_eq!(router.reconcile(), 1);
        let back = switch_target(&a);
        assert_eq!(back.redemption_id(), None);
        router.switched(a.conn, back);
        assert_eq!(router.current(a.conn), None);
        assert_eq!(router.reconcile(), 0);
    }

    #[test]
    fn changing_pools_moves_the_rigs_in_place() {
        use hashu_core::redemption::PoolTarget;
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let a = router.assign(ConnectionId::next());
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        assert_eq!(router.reconcile(), 1);
        let target = switch_target(&a);
        router.switched(a.conn, target);
        assert_eq!(router.reconcile(), 0);

        ledger
            .change_pools(
                &rid(1),
                PoolTarget {
                    pool_url: "stratum+tcp://bob:4444".into(),
                    worker_name: "bob.w".into(),
                    worker_password: None,
                },
                vec![],
            )
            .unwrap();
        assert_eq!(router.reconcile(), 1);
        let to = switch_target(&a);
        assert_eq!(to.redemption_id(), Some(rid(1)));
        assert_eq!(to.upstream(), "bob:4444");
        router.switched(a.conn, to);
        assert_eq!(router.current(a.conn), Some(rid(1)));
        assert_eq!(router.reconcile(), 0);
    }

    #[test]
    fn paused_redemption_gets_no_hashrate_until_resumed() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let a = router.assign(ConnectionId::next());
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        assert_eq!(router.reconcile(), 1);
        let target = switch_target(&a);
        router.switched(a.conn, target);
        assert_eq!(router.current(a.conn), Some(rid(1)));

        // Paused: the rig goes back to the default pool.
        ledger
            .pause(&rid(1), hashu_core::redemption::Pauser::Operator)
            .unwrap();
        assert_eq!(router.reconcile(), 1);
        let back = switch_target(&a);
        assert_eq!(back.redemption_id(), None);
        router.switched(a.conn, back);
        assert_eq!(router.reconcile(), 0);
        // A new rig isn't placed on it either.
        let b = router.assign(ConnectionId::next());
        assert_eq!(b.route.redemption_id(), None);

        // Resumed: the rigs come back.
        ledger
            .resume(&rid(1), hashu_core::redemption::Pauser::Operator)
            .unwrap();
        assert!(router.reconcile() >= 1);
        assert_eq!(switch_target(&a).redemption_id(), Some(rid(1)));
    }

    #[test]
    fn seamless_switches_spread_over_redemptions() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let conns: Vec<_> = (0..4)
            .map(|_| router.assign(ConnectionId::next()))
            .collect();
        open(&ledger, 1, "stratum+tcp://alice:3333", "a");
        open(&ledger, 2, "stratum+tcp://bob:3333", "b");
        assert_eq!(router.reconcile(), 4);
        let mut ids: Vec<_> = conns
            .iter()
            .map(|a| switch_target(a).redemption_id().unwrap())
            .collect();
        ids.sort_by_key(|i| *i.as_bytes());
        assert_eq!(ids, vec![rid(1), rid(1), rid(2), rid(2)]);
    }

    #[test]
    fn failed_seamless_switch_holds_on_default() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let a = router.assign(ConnectionId::next());
        open(&ledger, 1, "stratum+tcp://dead:3333", "a");
        assert_eq!(router.reconcile(), 1);
        let target = switch_target(&a);
        router.switch_failed(a.conn, &target, "no job");
        // The dead pool is not retried straight away.
        assert_eq!(router.reconcile(), 0);
        assert_eq!(router.current(a.conn), None);
    }

    #[test]
    fn stale_redemption_with_failed_next_goes_default() {
        let ledger = Arc::new(RedemptionLedger::new());
        open(&ledger, 1, "stratum+tcp://alice:3333", "a");
        let router = Router::new("default:3333", ledger.clone());
        let a = router.assign(ConnectionId::next());
        assert_eq!(a.route.redemption_id(), Some(rid(1)));
        open(&ledger, 2, "stratum+tcp://dead:3333", "b");
        ledger.credit_share(&rid(1), 1e9).unwrap();
        assert_eq!(router.reconcile(), 1);
        let t = switch_target(&a);
        assert_eq!(t.redemption_id(), Some(rid(2)));
        router.switch_failed(a.conn, &t, "no job");
        // Still bound to the finished redemption: next try is the default pool.
        assert_eq!(router.reconcile(), 1);
        assert_eq!(switch_target(&a).redemption_id(), None);
    }

    /// 1 TH/s in hashes per second.
    const TH: f64 = 1e12;

    /// Give `conn` a steady `th_s` TH/s over the last 60 s: one share a
    /// second at the matching difficulty, ending at `now`.
    fn warm(router: &Router, conn: ConnectionId, th_s: f64, now: Instant) {
        let diff = th_s * TH / HASHES_PER_DIFF_ONE as f64;
        {
            let mut inner = router.lock();
            let b = inner.conns.get_mut(&conn).unwrap();
            b.rate = RigRate::new(now - Duration::from_secs(60));
        }
        for s in (0..60).rev() {
            router.observe_share_at(conn, diff, now - Duration::from_secs(s), None);
        }
    }

    /// Open an order of `thh` terahash-hours' worth of TiH, so the rig
    /// sizes below (TH/s) read naturally.
    fn open_thh(ledger: &RedemptionLedger, n: u8, thh: u64) {
        let tih = (thh as f64 * hashu_core::denom::TIH_PER_THH).round() as u64;
        ledger
            .open(Redemption::new(
                rid(n),
                tih,
                format!("stratum+tcp://pool{n}:3333"),
                format!("w{n}"),
            ))
            .unwrap();
    }

    use hashu_core::redemption::HASHES_PER_DIFF_ONE;

    #[test]
    fn a_mint_is_down_once_its_rigs_are_gone_for_two_minutes() {
        let router = Router::new("pool:3333", Arc::new(RedemptionLedger::new()));
        let t0 = router.started_ms;
        let two = DOWN_AFTER.as_millis() as u64;
        // No rig since start.
        assert_eq!(router.down_since_at(None, t0 + two - 1), None);
        assert_eq!(router.down_since_at(None, t0 + two), Some(t0));
        // A rig connects: up.
        let conn = ConnectionId(1);
        router.assign_with(conn, Some(&serde_json::json!(["bc1qxyz.rig1", "x"])));
        assert_eq!(router.down_since_at(None, t0 + 10 * two), None);
        // It leaves: down again two minutes later, since it left.
        router.release(conn);
        let left = router.lock().served_until[&None];
        assert_eq!(router.down_since_at(None, left + two - 1), None);
        assert_eq!(router.down_since_at(None, left + two), Some(left));
        // A supplier's mint is separate.
        assert_eq!(router.down_since_at(Some("alice"), t0 + two), Some(t0));
    }

    #[test]
    fn rig_work_is_kept_per_authorize_user_across_reconnects() {
        let router = Router::new("pool:3333", Arc::new(RedemptionLedger::new()));
        let auth = serde_json::json!(["alice.rig1", "x"]);
        let a = router.assign_with(ConnectionId::next(), Some(&auth));
        router.observe_share(a.conn, 1.0, None);
        router.release(a.conn);
        let b = router.assign_with(ConnectionId::next(), Some(&auth));
        router.observe_share(b.conn, 1.0, None);
        // No authorize yet: labelled by connection until it sends one.
        let c = router.assign(ConnectionId::next());
        router.observe_share(c.conn, 2.0, None);
        let one = hashu_core::redemption::hashes_for_difficulty(1.0) as f64;
        assert_eq!(
            router.rig_work(),
            vec![
                ("alice.rig1".to_string(), 2.0 * one),
                (c.conn.to_string(), 2.0 * one),
            ]
        );
        router.identify(c.conn, &serde_json::json!(["bob.rig2", "x"]));
        router.observe_share(c.conn, 1.0, None);
        assert!(router.rig_work().contains(&("bob.rig2".to_string(), one)));
    }

    #[test]
    fn connections_sharing_a_user_are_numbered_on_the_chart() {
        let router = Router::new("pool:3333", Arc::new(RedemptionLedger::new()));
        let auth = serde_json::json!(["hashu.mrr", "x"]);
        let a = router.assign_with(ConnectionId::next(), Some(&auth));
        let b = router.assign_with(ConnectionId::next(), Some(&auth));
        // Authorize after the subscribe answer: numbered then.
        let c = router.assign(ConnectionId::next());
        router.identify(c.conn, &auth);
        router.observe_share(a.conn, 1.0, None);
        router.observe_share(b.conn, 2.0, None);
        router.observe_share(c.conn, 4.0, None);
        let one = hashu_core::redemption::hashes_for_difficulty(1.0) as f64;
        assert_eq!(
            router.rig_work(),
            vec![
                ("hashu.mrr".to_string(), one),
                ("hashu.mrr#2".to_string(), 2.0 * one),
                ("hashu.mrr#3".to_string(), 4.0 * one),
            ]
        );
        // The second drops and comes back: it gets #2 again.
        router.release(b.conn);
        let d = router.assign_with(ConnectionId::next(), Some(&auth));
        router.observe_share(d.conn, 1.0, None);
        assert!(router
            .rig_work()
            .contains(&("hashu.mrr#2".to_string(), 3.0 * one)));
    }

    #[test]
    fn credited_shares_feed_the_stated_efficiency() {
        let eff = Arc::new(RigEfficiency::new());
        eff.set("alice.rig1", Some(20.0)).unwrap();
        let router = Router::new("pool:3333", Arc::new(RedemptionLedger::new()))
            .with_efficiency(eff.clone());
        let a = router.assign_with(
            ConnectionId::next(),
            Some(&serde_json::json!(["alice.rig1", "x"])),
        );
        let b = router.assign(ConnectionId::next());
        // Shares on the default pool aren't delivered work.
        router.observe_share(a.conn, 1.0, None);
        assert_eq!(eff.delivered(&rid(1)), None);
        router.observe_share(a.conn, 1.0, Some(rid(1)));
        let d = eff.delivered(&rid(1)).unwrap();
        assert_eq!(d.j_per_th(), Some(20.0));
        // A rig with no authorize (so no stated efficiency) nulls it.
        router.observe_share(b.conn, 1.0, Some(rid(1)));
        assert_eq!(eff.delivered(&rid(1)).unwrap().j_per_th(), None);

        // Current rates: only rigs with a measured rate, by label.
        let now = Instant::now();
        warm(&router, a.conn, 2.0, now);
        let rates = router.operator_rig_rates();
        assert_eq!(rates.len(), 1);
        assert_eq!(rates[0].0, "alice.rig1");
        assert!((rates[0].1 / TH - 2.0).abs() < 0.2, "{rates:?}");
        warm(&router, b.conn, 1.0, now);
        let labels: Vec<_> = router
            .operator_rig_rates()
            .into_iter()
            .map(|r| r.0)
            .collect();
        assert_eq!(labels, vec!["alice.rig1".to_string(), b.conn.to_string()]);
    }

    #[test]
    fn rig_rate_tracks_shares_and_decays() {
        let t0 = Instant::now();
        let mut r = RigRate::new(t0);
        assert_eq!(r.rate(t0), None);
        // 10 TH/s: 1e13 hashes a second.
        for s in 1..=30 {
            r.observe(10.0 * TH, t0 + Duration::from_secs(s));
        }
        let at = t0 + Duration::from_secs(30);
        let est = r.rate(at).unwrap();
        assert!((est / (10.0 * TH) - 1.0).abs() < 0.05, "{est}");
        // Rig goes quiet: the estimate falls.
        let later = r.rate(at + RIG_RATE_TAU).unwrap();
        assert!(later < est * 0.6, "{later} vs {est}");
    }

    #[test]
    fn rig_rate_needs_a_few_shares() {
        let t0 = Instant::now();
        let mut r = RigRate::new(t0);
        r.observe(1e15, t0 + Duration::from_secs(20));
        assert_eq!(r.rate(t0 + Duration::from_secs(20)), None);
    }

    #[test]
    fn observed_shares_give_a_hashrate() {
        let router = Router::new("default:3333", Arc::new(RedemptionLedger::new()));
        let a = router.assign(ConnectionId::next());
        assert_eq!(router.hashrate_of(a.conn), None);
        warm(&router, a.conn, 100.0, Instant::now());
        let h = router.hashrate_of(a.conn).unwrap();
        assert!((h / (100.0 * TH) - 1.0).abs() < 0.05, "{h}");
    }

    #[test]
    fn large_rigs_take_large_orders_small_rigs_small_ones() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let now = Instant::now();
        let big = router.assign(ConnectionId::next());
        let small = router.assign(ConnectionId::next());
        warm(&router, big.conn, 200.0, now);
        warm(&router, small.conn, 0.5, now);
        // Small order first (older), large order second. 1 TiH over a
        // minute absorbs 60 TH/s, too little for the 200 TH/s rig.
        open_thh(&ledger, 1, 1);
        open_thh(&ledger, 2, 1000);
        assert_eq!(router.reconcile_at(now), 2);
        assert_eq!(switch_target(&big).redemption_id(), Some(rid(2)));
        assert_eq!(switch_target(&small).redemption_id(), Some(rid(1)));
    }

    #[test]
    fn small_order_is_capped_and_extra_rigs_stay_on_default() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let now = Instant::now();
        // Four 50 TH/s rigs; 5 THh needs 60 TH/s to finish in 5 minutes.
        let rigs: Vec<_> = (0..4)
            .map(|_| router.assign(ConnectionId::next()))
            .collect();
        for a in &rigs {
            warm(&router, a.conn, 50.0, now);
        }
        open_thh(&ledger, 1, 5);
        // Two rigs cover it (50 + 50 ≥ 60); the other two stay put.
        assert_eq!(router.reconcile_at(now), 2);
        let on_order = rigs
            .iter()
            .filter(|a| matches!(&*a.signal.borrow(), Signal::Switch(r) if r.redemption_id() == Some(rid(1))))
            .count();
        assert_eq!(on_order, 2);
        // Not re-signalled on later ticks.
        assert_eq!(router.reconcile_at(now), 0);
    }

    #[test]
    fn a_rate_cap_takes_the_first_rig_then_only_rigs_that_fit() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let now = Instant::now();
        // A big order: room for every rig without a cap.
        open_thh(&ledger, 1, 1_000);
        router.set_rate_cap(rid(1), Some(75.0 * TH));
        assert_eq!(router.rate_cap(&rid(1)), Some(75.0 * TH));
        let rigs: Vec<_> = (0..3)
            .map(|_| router.assign(ConnectionId::next()))
            .collect();
        // Rates 100, 60, 10 TH/s: placed slowest first.
        for (a, th) in rigs.iter().zip([100.0, 60.0, 10.0]) {
            warm(&router, a.conn, th, now);
            router.switched(
                a.conn,
                Route::Default {
                    upstream: "default:3333".into(),
                    account: None,
                },
            );
        }
        router.reconcile_at(now);
        let on = |i: usize| matches!(&*rigs[i].signal.borrow(), Signal::Switch(r) if r.redemption_id() == Some(rid(1)));
        // The 10 goes, then the 60 fits under 75 − 10; the 100 doesn't.
        assert!(on(2));
        assert!(on(1));
        assert!(!on(0));
        // Raise the cap: the 100 fits under 180 − 70.
        router.set_rate_cap(rid(1), Some(180.0 * TH));
        for i in [1, 2] {
            let to = match &*rigs[i].signal.borrow() {
                Signal::Switch(r) => r.clone(),
                _ => unreachable!("switched above"),
            };
            router.switched(rigs[i].conn, to);
        }
        router.reconcile_at(now);
        assert!(on(0));
        assert!(router.hashrate_to(&rid(1)) >= 70.0 * TH * 0.9);
        router.set_rate_cap(rid(1), None);
        assert_eq!(router.rate_cap(&rid(1)), None);
    }

    fn open_primed(ledger: &RedemptionLedger, n: u8, thh: u64, prime_th: f64) {
        let tih = (thh as f64 * hashu_core::denom::TIH_PER_THH).round() as u64;
        let pool = format!("stratum+tcp://pool{n}:3333");
        let worker = format!("02ab.w{n}");
        ledger
            .open(
                Redemption::new(rid(n), tih, pool.clone(), worker.clone()).with_prime(Some(
                    hashu_core::prime::Prime::new(pool, worker, (prime_th * TH) as u64),
                )),
            )
            .unwrap();
    }

    fn idle_rigs(router: &Router, rates: &[f64], now: Instant) -> Vec<Assignment> {
        let rigs: Vec<_> = rates
            .iter()
            .map(|_| router.assign(ConnectionId::next()))
            .collect();
        for (a, th) in rigs.iter().zip(rates) {
            warm(router, a.conn, *th, now);
            router.switched(
                a.conn,
                Route::Default {
                    upstream: "default:3333".into(),
                    account: None,
                },
            );
        }
        rigs
    }

    #[test]
    fn a_primed_key_takes_only_small_rigs_even_first() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let now = Instant::now();
        // A big order, primed at up to 8 TH/s.
        open_primed(&ledger, 1, 1_000, 8.0);
        let rigs = idle_rigs(&router, &[194.0, 6.0, 1.5, 1.0], now);
        router.reconcile_at(now);
        let on = |i: usize| matches!(&*rigs[i].signal.borrow(), Signal::Switch(r) if r.redemption_id() == Some(rid(1)));
        // Slowest first: 1 and 1.5 fit (2.5 ≤ 8); 6 more would pass 8, and
        // the 194 TH/s rig never fits.
        assert!(!on(0));
        assert!(!on(1));
        assert!(on(2));
        assert!(on(3));
    }

    #[test]
    fn a_primed_key_skips_unmeasured_rigs_and_fallback_pools_are_not_held() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        open_primed(&ledger, 1, 1_000, 8.0);
        // A rig with no measured rate isn't sent to a key being primed.
        let a = router.assign(ConnectionId::next());
        assert_ne!(a.route.redemption_id(), Some(rid(1)));
        // On a backup pool the cap doesn't apply.
        let r = ledger.get(&rid(1)).unwrap();
        let backup = Route::Redemption {
            id: rid(1),
            pool: 1,
            upstream: "b:1".into(),
            worker_name: "x".into(),
            worker_password: "x".into(),
        };
        assert_eq!(prime_cap(&r, &backup), None);
        let default = Route::Default {
            upstream: "d:1".into(),
            account: None,
        };
        assert_eq!(prime_cap(&r, &default), None);
        let plain = Redemption::new(rid(2), 1, "p".into(), "w".into());
        assert_eq!(prime_cap(&plain, &backup), None);
    }

    #[test]
    fn priming_is_given_up_when_no_small_rig_comes() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let now = Instant::now();
        open_primed(&ledger, 1, 1_000, 8.0);
        let rigs = idle_rigs(&router, &[194.0], now);
        router.reconcile_at(now);
        assert!(ledger.get(&rid(1)).unwrap().prime.is_some());
        assert!(!matches!(&*rigs[0].signal.borrow(), Signal::Switch(_)));
        router.reconcile_at(now + PRIME_WAIT + Duration::from_secs(1));
        assert!(ledger.get(&rid(1)).unwrap().prime.is_none());
        assert!(
            matches!(&*rigs[0].signal.borrow(), Signal::Switch(r) if r.redemption_id() == Some(rid(1)))
        );
    }

    #[test]
    fn a_starving_primed_order_takes_only_a_rig_that_fits() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let now = Instant::now();
        // Order 1 takes both rigs; then a primed order 2 starves.
        open_thh(&ledger, 1, 100_000);
        let rigs = idle_rigs(&router, &[194.0, 6.0], now);
        router.reconcile_at(now);
        for a in &rigs {
            let to = match &*a.signal.borrow() {
                Signal::Switch(r) => r.clone(),
                _ => unreachable!("both go to order 1"),
            };
            router.switched(a.conn, to);
        }
        open_primed(&ledger, 2, 1_000, 8.0);
        router.reconcile_at(now);
        router.reconcile_at(now + STARVE_AFTER);
        let to2 = |i: usize| matches!(&*rigs[i].signal.borrow(), Signal::Switch(r) if r.redemption_id() == Some(rid(2)));
        assert!(!to2(0));
        assert!(to2(1));
        // A rig that doesn't fit the cap.
        let r = ledger.get(&rid(2)).unwrap();
        let route = redemption_route(&r, &router.lock(), now).unwrap();
        assert!(!fits_prime(&r, &route, &router.lock(), rigs[0].conn, now));
        assert!(!fits_prime(
            &r,
            &route,
            &router.lock(),
            ConnectionId(u64::MAX),
            now
        ));
    }

    #[test]
    fn a_key_in_its_gate_keeps_its_rig_through_turns() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let now = Instant::now();
        open_primed(&ledger, 1, 1_000, 8.0);
        let rigs = idle_rigs(&router, &[6.0], now);
        router.reconcile_at(now);
        let to = switch_target(&rigs[0]);
        assert_eq!(to.redemption_id(), Some(rid(1)));
        router.switched(rigs[0].conn, to);
        // Its first share starts the gate.
        let o = ledger
            .credit_share_at(&rid(1), 1e6, Some(0), 1_000)
            .unwrap();
        assert!(o.unpaid);
        open_thh(&ledger, 2, 1_000);
        for m in 1..=4 {
            router.reconcile_at(now + Duration::from_secs(60 * m));
        }
        assert!(router
            .rigs_by_redemption()
            .get(&rid(1))
            .is_some_and(|v| v.len() == 1));
        assert!(
            !matches!(&*rigs[0].signal.borrow(), Signal::Switch(r) if r.redemption_id() == Some(rid(2)))
        );
    }

    #[test]
    fn capped_orders_send_new_connections_nowhere_once_rates_are_known() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let now = Instant::now();
        open_thh(&ledger, 1, 1);
        let a = router.assign(ConnectionId::next());
        assert_eq!(a.route.redemption_id(), Some(rid(1)));
        warm(&router, a.conn, 100.0, now);
        // The 100 TH/s rig alone finishes 1 TiH in 36 s: the order is
        // capped, so a new rig goes to the default pool.
        let b = router.assign(ConnectionId::next());
        assert_eq!(b.route.redemption_id(), None);
    }

    #[test]
    fn big_rig_with_only_small_orders_takes_the_oldest() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let now = Instant::now();
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 500.0, now);
        open_thh(&ledger, 1, 2);
        open_thh(&ledger, 2, 5);
        open_thh(&ledger, 3, 3);
        assert_eq!(router.reconcile_at(now), 1);
        assert_eq!(switch_target(&a).redemption_id(), Some(rid(1)));
    }

    #[test]
    fn rigs_go_oldest_first_whatever_the_order_size() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let now = Instant::now();
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 1.0, now);
        open_thh(&ledger, 1, 100);
        open_thh(&ledger, 2, 3);
        open_thh(&ledger, 3, 10);
        assert_eq!(router.reconcile_at(now), 1);
        assert_eq!(switch_target(&a).redemption_id(), Some(rid(1)));
    }

    #[test]
    fn unserved_orders_come_before_best_fit() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let now = Instant::now();
        let a = router.assign(ConnectionId::next());
        open_thh(&ledger, 1, 1000);
        let on_big = router.assign(ConnectionId::next());
        assert_eq!(on_big.route.redemption_id(), Some(rid(1)));
        warm(&router, on_big.conn, 1.0, now);
        warm(&router, a.conn, 100.0, now);
        // The 100 TH/s rig fits the 1000 TiH order, but the new 10 TiH
        // order has no rig, so it is served first.
        open_thh(&ledger, 2, 10);
        assert_eq!(router.reconcile_at(now), 1);
        assert_eq!(switch_target(&a).redemption_id(), Some(rid(2)));
    }

    #[test]
    fn starving_order_jumps_ahead_oldest_first() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 1.0, t0);
        open_thh(&ledger, 1, 1000);
        open_thh(&ledger, 2, 3);
        // Start the waiting clocks with no rig to place: the rig is
        // still holding on the default pool after a failed switch.
        router.lock().conns.get_mut(&a.conn).unwrap().fell_back_at = Some(t0);
        assert_eq!(router.reconcile_at(t0), 0);
        router.lock().conns.get_mut(&a.conn).unwrap().fell_back_at = None;
        // Both starved: oldest first.
        let later = t0 + STARVE_AFTER;
        assert_eq!(router.reconcile_at(later), 1);
        assert_eq!(switch_target(&a).redemption_id(), Some(rid(1)));
    }

    /// Deliver `frac` of order `n`'s hashes.
    fn fill(ledger: &RedemptionLedger, n: u8, frac: f64) {
        let r = ledger
            .active()
            .into_iter()
            .find(|r| r.id == rid(n))
            .unwrap();
        let diff = frac * r.target_hashes as f64 / HASHES_PER_DIFF_ONE as f64;
        ledger.credit_share(&rid(n), diff).unwrap();
    }

    #[test]
    fn a_dropped_pool_session_is_retried_before_marking_it_down() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        let auth = serde_json::json!(["acct.rig1", "x"]);
        let a = router.assign_with(ConnectionId::next(), Some(&auth));
        assert_eq!(a.route.redemption_id(), Some(rid(1)));
        // A newer first-half order a fresh rig would take instead.
        open_thh(&ledger, 2, 1000);
        fill(&ledger, 1, 0.6);
        router.pool_dropped_at(a.conn, &a.route, "pool closed", t0);
        router.release(a.conn);
        assert!(!router.lock().is_down(rid(1), 0, t0));
        // It reconnects (through the relay): back to order 1.
        let b = router.assign_with(ConnectionId::next(), Some(&auth));
        assert_eq!(b.route.redemption_id(), Some(rid(1)));
        // Drops close together count once; DROP_LIMIT spaced drops mark
        // the pool down.
        router.pool_dropped_at(b.conn, &b.route, "pool closed", t0 + Duration::from_secs(1));
        assert!(!router.lock().is_down(rid(1), 0, t0));
        let t1 = t0 + DROP_DEBOUNCE;
        router.pool_dropped_at(b.conn, &b.route, "pool closed", t1);
        assert!(!router.lock().is_down(rid(1), 0, t1));
        let t2 = t1 + DROP_DEBOUNCE;
        router.pool_dropped_at(b.conn, &b.route, "pool closed", t2);
        assert!(router.lock().is_down(rid(1), 0, t2));
    }

    #[test]
    fn a_lone_rig_on_an_order_past_half_is_not_taken_by_another_past_half() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        open_thh(&ledger, 2, 1000);
        fill(&ledger, 1, 0.8);
        fill(&ledger, 2, 0.6);
        // Both past half: the rig takes the oldest and stays there, even
        // once order 2 has waited past STARVE_AFTER (its only rig).
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 10.0, t0);
        assert_eq!(a.route.redemption_id(), Some(rid(1)));
        assert_eq!(router.reconcile_at(t0), 0);
        assert_eq!(router.reconcile_at(t0 + STARVE_AFTER), 0);
    }

    #[test]
    fn starving_order_takes_a_rig_from_a_shared_one() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        // Both rigs on order 1.
        let a = router.assign(ConnectionId::next());
        let b = router.assign(ConnectionId::next());
        warm(&router, a.conn, 8.0, t0);
        warm(&router, b.conn, 6.0, t0);
        assert_eq!(a.route.redemption_id(), Some(rid(1)));
        assert_eq!(b.route.redemption_id(), Some(rid(1)));
        open_thh(&ledger, 2, 1000);
        // Not starving yet: both stay.
        assert_eq!(router.reconcile_at(t0), 0);
        // Starved: one rig moves over, only one. Order 1 is in its first
        // half, so it keeps the bigger rig and gives up the smaller.
        assert_eq!(router.reconcile_at(t0 + STARVE_AFTER), 1);
        assert_eq!(switch_target(&b).redemption_id(), Some(rid(2)));
        assert_eq!(router.lock().conns[&a.conn].pending, None);
        // Served again: nothing more moves.
        assert_eq!(router.reconcile_at(t0 + STARVE_AFTER * 2), 0);
    }

    #[test]
    fn spare_rigs_spread_over_new_orders_within_seconds_and_then_stay() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        // Four rentals on order 1, the first one fastest.
        let rigs: Vec<_> = (0..4)
            .map(|_| router.assign(ConnectionId::next()))
            .collect();
        for (i, a) in rigs.iter().enumerate() {
            warm(&router, a.conn, 9.0 - i as f64, t0);
        }
        open_thh(&ledger, 2, 1000);
        open_thh(&ledger, 3, 1000);
        open_thh(&ledger, 4, 1000);
        assert_eq!(router.reconcile_at(t0), 0);
        assert_eq!(router.reconcile_at(t0 + STARVE_AFTER / 2), 0);
        // Ten seconds on, each new order gets one rig; order 1 keeps its
        // fastest.
        let t1 = t0 + STARVE_AFTER;
        assert_eq!(router.reconcile_at(t1), 3);
        let got: std::collections::HashSet<_> = rigs[1..]
            .iter()
            .map(|a| switch_target(a).redemption_id().unwrap())
            .collect();
        assert_eq!(got, [rid(2), rid(3), rid(4)].into_iter().collect());
        assert_eq!(router.lock().conns[&rigs[0].conn].pending, None);
        // Every order has a rig: nothing moves again.
        for k in 2..10 {
            assert_eq!(router.reconcile_at(t0 + STARVE_AFTER * k), 0);
        }
    }

    #[test]
    fn a_giving_order_keeps_its_fastest_rig_whatever_the_connection_order() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        // The smaller rig connected first.
        let a = router.assign(ConnectionId::next());
        let b = router.assign(ConnectionId::next());
        let c = router.assign(ConnectionId::next());
        warm(&router, a.conn, 1.0, t0);
        warm(&router, b.conn, 7.0, t0);
        warm(&router, c.conn, 3.0, t0);
        open_thh(&ledger, 2, 1000);
        assert_eq!(router.reconcile_at(t0), 0);
        assert_eq!(router.reconcile_at(t0 + STARVE_AFTER), 1);
        // The slowest goes (rigs are placed slowest first); the fastest
        // stays.
        assert_eq!(switch_target(&a).redemption_id(), Some(rid(2)));
        let inner = router.lock();
        assert_eq!(inner.conns[&c.conn].pending, None);
        assert_eq!(inner.conns[&b.conn].pending, None);
        assert_eq!(fastest_on(&inner, rid(1), t0 + STARVE_AFTER), Some(b.conn));
    }

    #[test]
    fn unrated_rigs_count_as_slower_than_rated_ones() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        router.assign(ConnectionId::next());
        router.assign(ConnectionId::next());
        let c = router.assign(ConnectionId::next());
        warm(&router, c.conn, 2.0, t0);
        let inner = router.lock();
        assert_eq!(fastest_on(&inner, rid(1), t0), Some(c.conn));
        drop(inner);
        // None rated: the oldest connection.
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        open_thh(&ledger, 1, 1000);
        let d = router.assign(ConnectionId::next());
        let _e = router.assign(ConnectionId::next());
        assert_eq!(fastest_on(&router.lock(), rid(1), t0), Some(d.conn));
    }

    #[test]
    fn an_order_past_half_keeps_its_fastest_rig_for_a_starving_one() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        let a = router.assign(ConnectionId::next());
        let b = router.assign(ConnectionId::next());
        warm(&router, a.conn, 8.0, t0);
        warm(&router, b.conn, 6.0, t0);
        open_thh(&ledger, 2, 1000);
        fill(&ledger, 1, 0.8);
        fill(&ledger, 2, 0.6);
        assert_eq!(router.reconcile_at(t0), 0);
        // Both past half: the smaller rig moves, the bigger one stays.
        assert_eq!(router.reconcile_at(t0 + STARVE_AFTER), 1);
        assert_eq!(switch_target(&b).redemption_id(), Some(rid(2)));
        assert_eq!(router.lock().conns[&a.conn].pending, None);
    }

    #[test]
    fn a_lone_rig_stays_on_its_order() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 8.0, t0);
        open_thh(&ledger, 2, 1000);
        assert_eq!(router.reconcile_at(t0), 0);
        // One miner: melt order, no flip-flopping.
        assert_eq!(router.reconcile_at(t0 + STARVE_AFTER), 0);
    }

    #[test]
    fn a_waiting_order_expects_a_spare_rig_once_it_starves() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        let a = router.assign(ConnectionId::next());
        let b = router.assign(ConnectionId::next());
        warm(&router, a.conn, 8.0, t0);
        warm(&router, b.conn, 6.0, t0);
        open_thh(&ledger, 2, 1000);
        router.reconcile_at(t0);
        let q = router.rig_queue_at(None, t0);
        assert_eq!(q.orders[&rid(1)].rigs, 2);
        assert_eq!(q.orders[&rid(2)].rigs, 0);
        assert_eq!(q.orders[&rid(2)].start_s, Some(STARVE_AFTER.as_secs_f64()));
    }

    #[test]
    fn finish_estimates_follow_the_sharing_rules() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        assert_eq!(router.new_order_finishes_at(None, &[1e15], t0), vec![None]);
        open_thh(&ledger, 1, 10);
        let a = router.assign(ConnectionId::next());
        let b = router.assign(ConnectionId::next());
        warm(&router, a.conn, 10.0, t0);
        warm(&router, b.conn, 10.0, t0);
        router.reconcile_at(t0);
        let q = router.rig_queue_at(None, t0);
        // 10 THh on 20 TH/s: half an hour.
        let alone = q.orders[&rid(1)].finish_s.unwrap();
        assert!((alone - 1800.0).abs() < 60.0, "{alone}");
        // A new 5 THh order would take a rig after the starve wait and
        // run on it: about 30 min; the first then ends later.
        let new = router.new_order_finishes_at(None, &[5.0 * 3600.0 * TH], t0)[0].unwrap();
        assert!((new - 1810.0).abs() < 60.0, "{new}");
        open_thh(&ledger, 2, 5);
        router.reconcile_at(t0);
        let f = router.finish_times();
        assert!(f[&rid(1)] > alone + 300.0, "{:?}", f);
    }

    #[test]
    fn a_primed_keys_finish_estimate_follows_its_cap() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_primed(&ledger, 1, 1, 2.0);
        idle_rigs(&router, &[1.5, 10.0], t0);
        router.reconcile_at(t0);
        // 1 THh at no more than 2 TH/s: at least 30 min, not 3.
        let f = router.finish_times()[&rid(1)];
        assert!(f > 1700.0, "{f}");
    }

    #[test]
    fn a_free_rig_starts_a_new_order_now_and_no_rigs_means_no_estimate() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        assert_eq!(router.rig_queue_at(None, t0).new_order_start_s, None);
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 10.0, t0);
        let q = router.rig_queue_at(None, t0);
        assert_eq!(q.rigs, 1);
        assert_eq!(q.new_order_start_s, Some(0.0));
    }

    /// Today's fleet: a Bitaxe, magicbg02 and three rentals. A small
    /// order runs on the small rigs; the rentals join only as it grows.
    #[test]
    fn shares_follow_size_and_caps_pass_the_rest_on() {
        let split = proportional_split(
            100.0,
            &[(rid(1), 1.0, f64::INFINITY), (rid(2), 3.0, f64::INFINITY)],
        );
        assert_eq!((split[&rid(1)], split[&rid(2)]), (25.0, 75.0));
        // Order 2 is capped at 50: the rest goes to order 1.
        let split = proportional_split(100.0, &[(rid(1), 1.0, f64::INFINITY), (rid(2), 3.0, 50.0)]);
        assert_eq!((split[&rid(1)], split[&rid(2)]), (50.0, 50.0));
        // Everyone capped: the spare hashrate goes unshared.
        let split = proportional_split(100.0, &[(rid(1), 1.0, 10.0), (rid(2), 1.0, 20.0)]);
        assert_eq!((split[&rid(1)], split[&rid(2)]), (10.0, 20.0));
    }

    #[test]
    fn free_rigs_split_between_orders_by_size() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        let rigs: Vec<_> = (0..4)
            .map(|_| router.assign(ConnectionId::next()))
            .collect();
        for a in &rigs {
            warm(&router, a.conn, 5.0, t0);
        }
        open_thh(&ledger, 1, 1000);
        open_thh(&ledger, 2, 3000);
        assert_eq!(router.reconcile_at(t0), 4);
        let on = |n| {
            rigs.iter()
                .filter(|a| switch_target(a).redemption_id() == Some(rid(n)))
                .count()
        };
        assert_eq!((on(1), on(2)), (1, 3));
    }

    #[test]
    fn a_new_small_order_takes_small_rigs_from_a_whale() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        let open_pih = |n: u8, pih: f64| {
            let tih = (pih * 1024.0) as u64;
            ledger
                .open(Redemption::new(
                    rid(n),
                    tih,
                    format!("stratum+tcp://pool{n}:3333"),
                    format!("w{n}"),
                ))
                .unwrap();
        };
        open_pih(1, 500.0);
        let fleet = [0.689, 6.33, 67.6, 193.5, 193.5];
        let rigs: Vec<_> = fleet
            .iter()
            .map(|&th| {
                let a = router.assign(ConnectionId::next());
                warm(&router, a.conn, th, t0);
                a
            })
            .collect();
        router.reconcile_at(t0);
        for a in &rigs {
            assert_eq!(router.current(a.conn), Some(rid(1)));
        }
        open_pih(2, 6.3);
        // Waits its turn first.
        assert_eq!(router.reconcile_at(t0), 0);
        // Then the slowest spare, then the rigs nearest its share
        // (5.7 TH/s of 461): magicbg02 joins, the Bitaxe goes back.
        let mut t = t0 + STARVE_AFTER;
        assert_eq!(router.reconcile_at(t), 1);
        assert_eq!(switch_target(&rigs[0]).redemption_id(), Some(rid(2)));
        for _ in 0..4 {
            router.reconcile_at(t);
            for a in &rigs {
                let pending = router.lock().conns[&a.conn].pending.clone();
                if let Some(p) = pending {
                    router.switched(a.conn, p);
                }
            }
            t += STARVE_AFTER;
        }
        let on: Vec<_> = rigs
            .iter()
            .map(|a| router.current(a.conn) == Some(rid(2)))
            .collect();
        assert_eq!(on, vec![false, true, false, false, false]);
        assert_eq!(router.reconcile_at(t), 0, "and then stays");
    }

    /// What [`simulate`] saw: hashes each order got, when each first had a
    /// rig (seconds from the start), and how many times rigs moved.
    struct Sim {
        got: HashMap<RedemptionId, f64>,
        first: HashMap<RedemptionId, u64>,
        moves: usize,
        longest_wait: u64,
        /// Seconds each rig stayed on an order, per finished stay.
        stays: Vec<u64>,
    }

    /// Run `rigs` (connection, TH/s) for `secs` in 10 s steps from `t0`:
    /// each step they mine for their order, the router reconciles, and
    /// switches land at once.
    fn simulate(
        router: &Router,
        ledger: &RedemptionLedger,
        rigs: &[(ConnectionId, f64)],
        t0: Instant,
        secs: u64,
    ) -> Sim {
        let mut sim = Sim {
            got: HashMap::new(),
            first: HashMap::new(),
            moves: 0,
            longest_wait: 0,
            stays: Vec::new(),
        };
        let mut on_at: HashMap<ConnectionId, (Option<RedemptionId>, u64)> = HashMap::new();
        let mut waiting: HashMap<RedemptionId, u64> = HashMap::new();
        for k in (0..=secs).step_by(10) {
            let t = t0 + Duration::from_secs(k);
            for &(c, th) in rigs {
                let diff = th * TH * 10.0 / HASHES_PER_DIFF_ONE as f64;
                router.observe_share_at(c, diff, t, None);
                if let Some(id) = router.current(c) {
                    let _ = ledger.credit_share(&id, diff);
                    *sim.got.entry(id).or_default() += th * TH * 10.0;
                }
            }
            sim.moves += router.reconcile_at(t);
            for &(c, _) in rigs {
                let pending = router.lock().conns[&c].pending.clone();
                if let Some(p) = pending {
                    router.switched(c, p);
                }
            }
            for &(c, _) in rigs {
                let now_on = router.current(c);
                match on_at.get(&c).copied() {
                    Some((prev, since)) if prev != now_on => {
                        if prev.is_some() {
                            sim.stays.push(k - since);
                        }
                        on_at.insert(c, (now_on, k));
                    }
                    None => {
                        on_at.insert(c, (now_on, k));
                    }
                    _ => {}
                }
            }
            let on: Vec<_> = rigs
                .iter()
                .filter_map(|(c, _)| router.current(*c))
                .collect();
            for r in ledger.active() {
                if on.contains(&r.id) {
                    sim.first.entry(r.id).or_insert(k);
                    waiting.remove(&r.id);
                } else {
                    let since = *waiting.entry(r.id).or_insert(k);
                    sim.longest_wait = sim.longest_wait.max(k - since);
                }
            }
        }
        sim
    }

    #[test]
    fn with_more_orders_than_rigs_orders_take_turns() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 10.0, t0);
        open_thh(&ledger, 2, 1000);
        open_thh(&ledger, 3, 1000);
        let sim = simulate(&router, &ledger, &[(a.conn, 10.0)], t0, 3600);
        // Each order starts within two turns; then they go round, each
        // waiting two turns (the first order, ahead from the start, once
        // waits longer); the rig moves about once a turn.
        let turn = TURN.as_secs();
        for n in 1..=3 {
            assert!(
                sim.first[&rid(n)] <= 2 * turn + 20,
                "order {n} started late"
            );
        }
        assert!(sim.longest_wait <= 4 * turn, "{}", sim.longest_wait);
        assert!(
            sim.moves as u64 <= 3600 / turn + 2,
            "{} moves in an hour",
            sim.moves
        );
        // Equal orders, equal hashes, within a turn's work.
        let total: f64 = sim.got.values().sum();
        for n in 1..=3 {
            let share = sim.got[&rid(n)] / total;
            assert!((share - 1.0 / 3.0).abs() < 0.1, "order {n}: {share}");
        }
    }

    #[test]
    fn four_rigs_and_five_orders_take_turns() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        let rigs: Vec<_> = (0..4)
            .map(|_| {
                let a = router.assign(ConnectionId::next());
                warm(&router, a.conn, 10.0, t0);
                (a.conn, 10.0)
            })
            .collect();
        for n in 1..=5 {
            open_thh(&ledger, n, 1000);
        }
        let sim = simulate(&router, &ledger, &rigs, t0, 3600);
        let total: f64 = sim.got.values().sum();
        let shares: Vec<f64> = (1..=5).map(|n| sim.got[&rid(n)] / total).collect();
        let mean_stay = sim.stays.iter().sum::<u64>() as f64 / sim.stays.len() as f64;
        let turn = TURN.as_secs();
        // Four first placements, then one hand-over a turn.
        assert!(
            sim.moves as u64 <= 4 + 3600 / turn + 1,
            "{} moves",
            sim.moves
        );
        // Each order a fifth of the hashes.
        for (n, share) in shares.iter().enumerate() {
            assert!((share - 0.2).abs() < 0.02, "order {}: {share}", n + 1);
        }
        // A rig stays about four turns (four rigs, five orders), and an
        // order waits about one.
        assert!(
            (3.0 * turn as f64..5.0 * turn as f64).contains(&mean_stay),
            "mean stay {mean_stay} s"
        );
        assert!(sim.stays.iter().all(|s| *s >= turn), "{:?}", sim.stays);
        assert!(sim.longest_wait <= 2 * turn, "{}", sim.longest_wait);
    }

    /// A small, seeded random source for the rental simulation.
    struct Rng(u64);

    impl Rng {
        /// Uniform in [0, 1).
        fn next(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }

        /// Log-uniform in [lo, hi).
        fn log(&mut self, lo: f64, hi: f64) -> f64 {
            (lo.ln() + self.next() * (hi / lo).ln()).exp()
        }
    }

    /// What [`sold_out`] measured.
    #[derive(Debug, Default)]
    struct Fleet {
        /// Live rigs' summed TH/s: mean, lowest, highest.
        rate_th: (f64, f64, f64),
        /// Share of the base rigs' work done with no order to mine
        /// (idle hashrate).
        base_idle: f64,
        /// Extra rigs rented by the checks, and their TH·h.
        extra_rigs: usize,
        extra_th_h: f64,
        orders_sold: usize,
        orders_done: usize,
        /// Orders open (redeemed, not filled): mean and most.
        open: (f64, usize),
        /// Backlog in hours (owed ÷ live rate): mean and most.
        backlog_h: (f64, f64),
        /// Share of the time more orders were open than rigs while the
        /// backlog was under 6 h.
        crowded: f64,
        /// Redeem to first hash, s: median and worst, for orders below
        /// the median size, then at or above it.
        first_small: (u64, u64),
        first_large: (u64, u64),
        /// Redeem to last hash, s: same split, filled orders.
        fill_small: (u64, u64),
        fill_large: (u64, u64),
        /// Orders that took over 6 h from redeem to last hash (open ones
        /// count once they pass 6 h).
        over_6h: usize,
        moves_per_min: f64,
        /// Longest an order whose only rig's rental ended went without a
        /// rig, s.
        longest_changeover_gap: u64,
        /// Hashes the rigs mined on open orders minus hashes credited.
        lost_hashes: f64,
        /// Of what was redeemed, the share delivered by the end.
        delivered_share: f64,
        mean_stay_s: f64,
        pass_ms: f64,
    }

    /// `lanes` lanes of back-to-back 6 h rentals over `hours`, lane `i`
    /// starting `i`/`lanes` of 6 h in (no two change over together), each
    /// rental a log-random speed, all scaled so the live total averages
    /// `mean_th` TH/s over the run.
    fn lanes(lanes: u64, hours: u64, mean_th: f64, rng: &mut Rng) -> Vec<(u64, u64, f64)> {
        const RENTAL: u64 = 6 * 3600;
        let secs = hours * 3600;
        let mut rentals = Vec::new();
        for lane in 0..lanes {
            // The lane's rental running at the start began before it.
            let mut s = (lane * RENTAL / lanes) as i64 - RENTAL as i64;
            while s < secs as i64 {
                let start = s.max(0) as u64;
                let end = ((s + RENTAL as i64) as u64).min(secs);
                rentals.push((start, end, rng.log(0.7, 200.0)));
                s += RENTAL as i64;
            }
        }
        let work: f64 = rentals.iter().map(|r| (r.1 - r.0) as f64 * r.2).sum();
        let k = mean_th * secs as f64 / work;
        rentals.iter().map(|&(a, b, th)| (a, b, th * k)).collect()
    }

    /// A rental: starts at s, ends at s, TH/s.
    type Rental = (u64, u64, f64);
    /// Check every s, renting this many rigs.
    type Check = (u64, usize);
    /// Share of the window buyers want at time s.
    type Demand = fn(u64) -> f64;

    /// How [`sold_out`] sells and rents.
    struct Plan<'a> {
        /// Rentals that mine from the start.
        rentals: &'a [(u64, u64, f64)],
        /// Rentals whose next 24 h are for sale (the base lanes).
        sell_from: &'a [(u64, u64, f64)],
        /// Share of the window buyers want at time s: 1 is sold out.
        demand: fn(u64) -> f64,
        /// Every `.0` s, rent `.1` rigs for 6 h, together fast enough to
        /// clear the redeemed work in 6 h with what already runs then
        /// (earlier rentals count for the part of the 6 h they still run).
        rent: Option<Check>,
        secs: u64,
    }

    /// Steady: always sold out.
    fn sold_out_demand(_: u64) -> f64 {
        1.0
    }

    /// Rises from a tenth to sold out at 24 h and falls back by 48 h.
    fn wave_demand(s: u64) -> f64 {
        let x = s as f64 / (48.0 * 3600.0) * std::f64::consts::TAU;
        0.1 + 0.9 * (0.5 - 0.5 * x.cos())
    }

    /// Buyers take what the rolling 24 h window (every base rental's next
    /// 24 h, started or not) has left, times the demand, beyond what is
    /// sold and not yet delivered: log-random orders sized so 100 fill
    /// a window (1 to 3,100 parts in 38,400). Each redeems at a random
    /// time within 3 h. Rigs switch in place at once; 10 s steps.
    fn sold_out(plan: &Plan, rng: &mut Rng) -> Fleet {
        const PIH: f64 = (1u64 << 50) as f64;
        const SIX_H: u64 = 6 * 3600;
        let secs = plan.secs;
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        let mut f = Fleet::default();
        let mut rentals = plan.rentals.to_vec();
        let window_at = |k: u64, of: &[(u64, u64, f64)], span: u64| -> f64 {
            of.iter()
                .map(|&(a, b, th)| {
                    let (a, b) = (a.max(k), b.min(k + span));
                    b.saturating_sub(a) as f64 * th * TH
                })
                .sum()
        };
        let unit = window_at(0, plan.sell_from, 24 * 3600) / 100.0 / (3099.0 / 3100f64.ln());
        let size = |rng: &mut Rng| rng.log(1.0, 3100.0) * unit;
        // Sold, not yet redeemed: (redeems at s, hashes).
        let mut pending: Vec<(u64, f64)> = Vec::new();
        let mut next_size = size(rng);
        let mut live: Vec<(ConnectionId, f64, u64)> = Vec::new();
        // Redeemed: (at s, hashes)
        let mut opened: HashMap<RedemptionId, (u64, f64)> = HashMap::new();
        let mut first: HashMap<RedemptionId, u64> = HashMap::new();
        let mut changeover: HashMap<RedemptionId, u64> = HashMap::new();
        // (size, redeem to first hash, redeem to last)
        let mut done: Vec<(f64, u64, u64)> = Vec::new();
        let mut on_at: HashMap<ConnectionId, (Option<RedemptionId>, u64)> = HashMap::new();
        let mut stays: Vec<u64> = Vec::new();
        let (mut mined, mut credited, mut redeemed) = (0.0f64, 0.0f64, 0.0f64);
        let (mut moves, mut pass, mut passes, mut next_id) = (0usize, Duration::ZERO, 0u32, 0u32);
        let (mut rate_sum, mut rate_lo, mut rate_hi) = (0.0f64, f64::INFINITY, 0.0f64);
        let (mut open_sum, mut backlog_sum, mut crowded) = (0.0f64, 0.0f64, 0u32);
        let (mut base_work, mut base_idle) = (0.0f64, 0.0f64);
        let mut base_conns = std::collections::HashSet::new();
        let owed_of = |ledger: &RedemptionLedger| -> f64 {
            ledger
                .active()
                .iter()
                .map(|r| r.target_hashes.saturating_sub(r.accumulated_hashes) as f64)
                .sum()
        };
        for k in (0..secs).step_by(10) {
            let t = t0 + Duration::from_secs(k);
            // Sell what the window has left.
            let owed = owed_of(&ledger) + pending.iter().map(|p| p.1).sum::<f64>();
            let mut left = window_at(k, plan.sell_from, 24 * 3600) * (plan.demand)(k) - owed;
            while next_size <= left {
                left -= next_size;
                let at = k + (rng.next() * 3.0 * 3600.0) as u64 / 10 * 10;
                pending.push((at, next_size));
                f.orders_sold += 1;
                next_size = size(rng);
            }
            // Redeem.
            pending.retain(|&(at, h)| {
                if at > k {
                    return true;
                }
                next_id += 1;
                let mut b = [7u8; 16];
                b[..4].copy_from_slice(&next_id.to_le_bytes());
                let id = RedemptionId::from_bytes(b);
                let per = hashu_core::denom::HASHES_PER_TIH as f64;
                let tih = (h / per).round().max(1.0) as u64;
                ledger
                    .open(Redemption::new(
                        id,
                        tih,
                        "stratum+tcp://pool:3333".into(),
                        "w".into(),
                    ))
                    .unwrap();
                opened.insert(id, (k, tih as f64 * per));
                redeemed += tih as f64 * per;
                false
            });
            // The check: rent what clears the redeemed work in 6 h.
            if let Some((every, rigs)) = plan.rent {
                if k > 0 && k % every == 0 {
                    let running = window_at(k, &rentals, SIX_H) / SIX_H as f64;
                    let need = owed_of(&ledger) / SIX_H as f64 - running;
                    if need > 0.0 {
                        let speeds: Vec<f64> = (0..rigs).map(|_| rng.log(0.7, 200.0)).collect();
                        let sum: f64 = speeds.iter().sum();
                        for s in speeds {
                            let th = s / sum * need / TH;
                            rentals.push((k, (k + SIX_H).min(secs), th));
                            f.extra_rigs += 1;
                            f.extra_th_h += th * ((k + SIX_H).min(secs) - k) as f64 / 3600.0;
                        }
                    }
                }
            }
            // Rentals ending give way; new ones connect.
            live.retain(|&(c, _, end)| {
                if end > k {
                    return true;
                }
                if let Some(id) = router.current(c) {
                    if live_on(&router, id) == 1 {
                        changeover.insert(id, k);
                    }
                }
                router.release(c);
                on_at.remove(&c);
                false
            });
            for &(start, end, th) in &rentals {
                if start <= k && start + 10 > k && end > k {
                    let a = router.assign(ConnectionId::next());
                    warm(&router, a.conn, th, t);
                    live.push((a.conn, th, end));
                    if plan.sell_from.contains(&(start, end, th)) {
                        base_conns.insert(a.conn);
                    }
                }
            }
            let total: f64 = live.iter().map(|l| l.1).sum();
            rate_sum += total;
            rate_lo = rate_lo.min(total);
            rate_hi = rate_hi.max(total);
            for &(c, th, _) in &live {
                if base_conns.contains(&c) {
                    base_work += th;
                    if router.current(c).is_none() {
                        base_idle += th;
                    }
                }
                let diff = th * TH * 10.0 / HASHES_PER_DIFF_ONE as f64;
                router.observe_share_at(c, diff, t, None);
                if let Some(id) = router.current(c) {
                    let get = || {
                        ledger
                            .active()
                            .iter()
                            .find(|r| r.id == id)
                            .map(|r| r.accumulated_hashes)
                    };
                    let before = get();
                    let _ = ledger.credit_share(&id, diff);
                    if before.is_some() {
                        mined += th * TH * 10.0;
                    }
                    credited += match (before, get()) {
                        (Some(b), Some(a)) => (a - b) as f64,
                        (Some(_), None) => th * TH * 10.0,
                        _ => 0.0,
                    };
                }
            }
            let started = std::time::Instant::now();
            moves += router.reconcile_at(t);
            pass += started.elapsed();
            passes += 1;
            for &(c, _, _) in &live {
                let p = router.lock().conns[&c].pending.clone();
                if let Some(p) = p {
                    router.switched(c, p);
                }
                let now_on = router.current(c);
                match on_at.get(&c).copied() {
                    Some((prev, since)) if prev != now_on => {
                        if prev.is_some() {
                            stays.push(k - since);
                        }
                        on_at.insert(c, (now_on, k));
                    }
                    None => {
                        on_at.insert(c, (now_on, k));
                    }
                    _ => {}
                }
            }
            let on: std::collections::HashSet<_> = live
                .iter()
                .filter_map(|(c, _, _)| router.current(*c))
                .collect();
            let active = ledger.active();
            let ids: Vec<RedemptionId> = active.iter().map(|r| r.id).collect();
            open_sum += ids.len() as f64;
            f.open.1 = f.open.1.max(ids.len());
            let backlog = owed_of(&ledger) / (total * TH).max(1.0) / 3600.0;
            backlog_sum += backlog;
            f.backlog_h.1 = f.backlog_h.1.max(backlog);
            if ids.len() > live.len() && backlog < 6.0 {
                crowded += 1;
            }
            for id in &ids {
                if on.contains(id) {
                    first.entry(*id).or_insert(k - opened[id].0);
                    if let Some(since) = changeover.remove(id) {
                        f.longest_changeover_gap = f.longest_changeover_gap.max(k - since);
                    }
                }
            }
            let gone: Vec<RedemptionId> = opened
                .keys()
                .filter(|id| !ids.contains(id))
                .copied()
                .collect();
            for id in gone {
                let (at, size) = opened.remove(&id).unwrap();
                done.push((size, first.get(&id).copied().unwrap_or(k - at), k - at));
                changeover.remove(&id);
            }
        }
        let steps = passes as f64;
        f.rate_th = (rate_sum / steps, rate_lo, rate_hi);
        f.open.0 = open_sum / steps;
        f.backlog_h.0 = backlog_sum / steps;
        f.crowded = crowded as f64 / steps;
        f.base_idle = base_idle / base_work.max(1e-9);
        // Waits, split at the median size; open orders count their
        // first-hash wait so far.
        let mut all: Vec<(f64, u64, Option<u64>)> =
            done.iter().map(|&(s, a, b)| (s, a, Some(b))).collect();
        for (id, &(at, size)) in &opened {
            all.push((size, first.get(id).copied().unwrap_or(secs - at), None));
        }
        f.over_6h = done.iter().filter(|d| d.2 > SIX_H).count()
            + opened.values().filter(|o| secs - o.0 > SIX_H).count();
        let mut sizes: Vec<f64> = all.iter().map(|x| x.0).collect();
        sizes.sort_by(f64::total_cmp);
        let mid = sizes.get(sizes.len() / 2).copied().unwrap_or(0.0);
        let stat = |mut v: Vec<u64>| -> (u64, u64) {
            v.sort_unstable();
            (
                v.get(v.len() / 2).copied().unwrap_or(0),
                v.last().copied().unwrap_or(0),
            )
        };
        let pick = |large: bool, fill: bool| {
            stat(
                all.iter()
                    .filter(|x| (x.0 >= mid) == large)
                    .filter_map(|x| if fill { x.2 } else { Some(x.1) })
                    .collect(),
            )
        };
        f.first_small = pick(false, false);
        f.first_large = pick(true, false);
        f.fill_small = pick(false, true);
        f.fill_large = pick(true, true);
        f.orders_done = done.len();
        f.moves_per_min = moves as f64 * 60.0 / secs as f64;
        f.lost_hashes = mined - credited;
        f.delivered_share = 1.0 - owed_of(&ledger) / redeemed.max(1.0);
        f.mean_stay_s = stays.iter().sum::<u64>() as f64 / stays.len().max(1) as f64;
        f.pass_ms = pass.as_secs_f64() * 1000.0 / steps;
        let _ = PIH;
        f
    }

    /// Rigs heading to order `id`.
    fn live_on(router: &Router, id: RedemptionId) -> usize {
        router
            .lock()
            .conns
            .values()
            .filter(|b| b.effective().redemption_id() == Some(id))
            .count()
    }

    /// Quick: 3 lanes sold out a day ahead, 12 h, with the 3 h check.
    #[test]
    fn three_lanes_sold_out_a_day_ahead_renting_by_the_three_hour_check() {
        let mut rng = Rng(0x5eed);
        let base = lanes(3, 12, 150.0, &mut rng);
        let plan = Plan {
            rentals: &base,
            sell_from: &base,
            demand: sold_out_demand,
            rent: Some((3 * 3600, 10)),
            secs: 12 * 3600,
        };
        let f = sold_out(&plan, &mut rng);
        eprintln!("{f:#?}");
        assert!(f.orders_sold > 30, "{f:?}");
        // Nothing mined goes uncredited.
        assert!(f.lost_hashes.abs() < 1e6, "{f:?}");
        assert!(f.delivered_share > 0.99, "{f:?}");
        // Up to 65 orders on 3 to 13 rigs: every order is mining within
        // 40 min of redeeming, and one whose rental ended gets a rig
        // back within 45 min.
        assert!(f.first_small.1.max(f.first_large.1) <= 40 * 60, "{f:?}");
        assert!(f.longest_changeover_gap <= 45 * 60, "{f:?}");
        // The 3 h check rented, and most orders finish within 6 h.
        assert!(f.extra_rigs > 0, "{f:?}");
        assert!(f.over_6h * 4 <= f.orders_sold, "{f:?}");
    }

    #[test]
    #[ignore = "measurement: cargo test -p hashu-proxy --release rental_plans -- --ignored --nocapture"]
    fn rental_plans() {
        let demands: [(&str, Demand); 2] = [("sold out", sold_out_demand), ("wave", wave_demand)];
        for seed in [0x5eed, 0xbeef, 0xcafe] {
            for (dname, demand) in demands {
                let mut rng = Rng(seed);
                let base = lanes(3, 48, 150.0, &mut rng);
                let ten = lanes(10, 48, 500.0, &mut rng);
                let cases: [(&str, &[Rental], Option<Check>); 5] = [
                    ("3 lanes", &base, None),
                    ("10 lanes", &ten, None),
                    ("3 + check 3h", &base, Some((3 * 3600, 10))),
                    ("3 + check 6h", &base, Some((6 * 3600, 10))),
                    ("3 + check 1h", &base, Some((3600, 10))),
                ];
                for (name, rentals, rent) in cases {
                    let plan = Plan {
                        rentals,
                        sell_from: &base,
                        demand,
                        rent,
                        secs: 48 * 3600,
                    };
                    let mut r = Rng(seed ^ 0x9e37);
                    eprintln!("{seed:x} {dname} {name}: {:?}", sold_out(&plan, &mut r));
                }
            }
        }
    }

    #[test]
    fn a_small_order_beside_a_whale_gets_turns_by_its_share() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 100_000);
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 10.0, t0);
        // A tenth of the whale: it is owed about a tenth of the rig.
        open_thh(&ledger, 2, 10_000);
        let sim = simulate(&router, &ledger, &[(a.conn, 10.0)], t0, 4 * 3600);
        let total: f64 = sim.got.values().sum();
        let small = sim.got[&rid(2)] / total;
        assert!((0.04..0.2).contains(&small), "small got {small}");
        // Neither starves: the small one starts within three turns (once
        // it is behind by half a turn's work) and both keep getting
        // turns.
        assert!(
            sim.first[&rid(2)] <= 3 * TURN.as_secs(),
            "{}",
            sim.first[&rid(2)]
        );
        assert!(sim.longest_wait < 3600, "{}", sim.longest_wait);
    }

    #[test]
    fn an_only_rig_stays_a_turn_before_it_moves() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 10.0, t0);
        router.reconcile_at(t0);
        open_thh(&ledger, 2, 1000);
        let mut t = t0;
        while t < t0 + TURN {
            assert_eq!(router.reconcile_at(t), 0);
            t += STARVE_AFTER;
        }
        assert_eq!(router.reconcile_at(t0 + TURN + STARVE_AFTER), 1);
        assert_eq!(switch_target(&a).redemption_id(), Some(rid(2)));
    }

    #[test]
    fn a_waiting_order_expects_the_only_rig_when_its_turn_is_up() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 10.0, t0);
        router.reconcile_at(t0);
        open_thh(&ledger, 2, 1000);
        open_thh(&ledger, 3, 1000);
        let t1 = t0 + TURN / 2;
        router.reconcile_at(t1);
        let q = router.rig_queue_at(None, t1);
        let turn = TURN.as_secs_f64();
        let half = turn / 2.0;
        // 1000 THh at 10 TH/s takes 100 h: turns come far sooner.
        assert_eq!(q.orders[&rid(2)].start_s, Some(turn - half));
        assert_eq!(q.orders[&rid(3)].start_s, Some(2.0 * turn - half));
        assert_eq!(q.new_order_start_s, Some(3.0 * turn - half));
    }

    #[test]
    fn a_rig_on_a_pool_that_ignores_the_starting_difficulty_stays_longer() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 10.0, t0);
        router.reconcile_at(t0);
        open_thh(&ledger, 2, 1000);
        // Like Hashpool: asked for 4,096, it starts the session at its
        // own fixed 64.
        router.start_difficulty(a.conn, &a.route, 4096, 64.0);
        assert!(router.ignores_start_difficulty(rid(1), 0));
        let mut t = t0;
        while t < t0 + SLOW_START_TURN {
            assert_eq!(router.reconcile_at(t), 0, "{:?}", t - t0);
            t += STARVE_AFTER;
        }
        assert_eq!(router.reconcile_at(t), 1);
        assert_eq!(switch_target(&a).redemption_id(), Some(rid(2)));
        // A pool that starts near the hint (rounded its own way) gets
        // normal turns again.
        router.start_difficulty(a.conn, &a.route, 4096, 4000.0);
        assert!(!router.ignores_start_difficulty(rid(1), 0));
    }

    #[test]
    fn a_small_rigs_switch_cannot_clear_a_slow_start_pool() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        open_thh(&ledger, 1, 1000);
        let a = router.assign(ConnectionId::next());
        // Hashpool: a rental asks for 65,536 and starts at 8,192.
        router.start_difficulty(a.conn, &a.route, 65_536, 8192.0);
        assert!(router.ignores_start_difficulty(rid(1), 0));
        // A 7 TH/s rig asks for 4,096 and starts at the same 8,192: that
        // looks met but proves nothing.
        router.start_difficulty(a.conn, &a.route, 4096, 8192.0);
        assert!(router.ignores_start_difficulty(rid(1), 0));
        // A hint well above 8,192 that the pool meets does.
        router.start_difficulty(a.conn, &a.route, 65_536, 65_536.0);
        assert!(!router.ignores_start_difficulty(rid(1), 0));
    }

    #[test]
    fn a_rig_that_moves_by_reconnecting_stays_longer_from_when_it_is_back() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = operator_router(ledger.clone());
        let ip: std::net::IpAddr = "203.0.113.7".parse().unwrap();
        let auth = serde_json::json!(["hashu.mrr1", "pw=op"]);
        open_thh(&ledger, 1, 1000);
        let a = router.assign_with(ConnectionId::next(), Some(&auth));
        router.peer(a.conn, ip, false);
        assert_eq!(a.route.redemption_id(), Some(rid(1)));
        // It can't switch in place to order 2: closed, and back later.
        open_thh(&ledger, 2, 1000);
        let target = redemption_route(
            &ledger
                .active()
                .into_iter()
                .find(|r| r.id == rid(2))
                .unwrap(),
            &router.lock(),
            Instant::now(),
        )
        .unwrap();
        router.reconnecting_to(a.conn, &target);
        router.release(a.conn);
        let b = ConnectionId::next();
        router.peer(b, ip, false);
        let back = router.assign_with(b, Some(&auth));
        assert_eq!(back.route.redemption_id(), Some(rid(2)));
        let t0 = Instant::now();
        warm(&router, b, 10.0, t0);
        assert_eq!(router.lock().turn_of(b), SLOW_START_TURN);
        // Its stay counts from its return: no move for the long turn.
        let mut t = t0;
        while t < t0 + SLOW_START_TURN - STARVE_AFTER {
            assert_eq!(router.reconcile_at(t), 0, "{:?}", t - t0);
            t += STARVE_AFTER;
        }
    }

    #[test]
    fn start_estimates_count_the_longer_turn_on_a_slow_start_pool() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone());
        let t0 = Instant::now();
        open_thh(&ledger, 1, 1000);
        let a = router.assign(ConnectionId::next());
        warm(&router, a.conn, 10.0, t0);
        router.reconcile_at(t0);
        router.start_difficulty(a.conn, &a.route, 4096, 64.0);
        open_thh(&ledger, 2, 1000);
        router.reconcile_at(t0);
        let q = router.rig_queue_at(None, t0);
        assert_eq!(
            q.orders[&rid(2)].start_s,
            Some(SLOW_START_TURN.as_secs_f64())
        );
    }

    #[test]
    fn small_orders_run_on_small_rigs_and_rentals_join_as_orders_grow() {
        const PIH: f64 = (1u64 << 50) as f64;
        let fleet = [
            ("bitaxe", 0.689),
            ("magicbg02", 6.33),
            ("mmr", 67.6),
            ("mrr-1", 193.5),
            ("mrr-2", 193.5),
        ];
        for (pih, want) in [
            // 1 PiH in 5 min needs 3.75 TH/s: Bitaxe, then magicbg02.
            (1.0, vec!["bitaxe", "magicbg02"]),
            // 6.3 PiH needs 23.7 TH/s: mmr joins.
            (6.3, vec!["bitaxe", "magicbg02", "mmr"]),
            // 60 PiH needs 225 TH/s: one big rental too.
            (60.0, vec!["bitaxe", "magicbg02", "mmr", "mrr-1"]),
            (500.0, vec!["bitaxe", "magicbg02", "mmr", "mrr-1", "mrr-2"]),
        ] {
            let ledger = Arc::new(RedemptionLedger::new());
            let router = Router::new("default:3333", ledger.clone());
            let now = Instant::now();
            let rigs: Vec<_> = fleet
                .iter()
                .map(|(name, th)| {
                    let a = router.assign(ConnectionId::next());
                    warm(&router, a.conn, *th, now);
                    (*name, a)
                })
                .collect();
            let h = pih * PIH;
            let tih = (h / hashu_core::denom::HASHES_PER_TIH as f64).round() as u64;
            ledger
                .open(Redemption::new(
                    rid(1),
                    tih,
                    "stratum+tcp://pool1:3333".into(),
                    "w1".into(),
                ))
                .unwrap();
            router.reconcile_at(now);
            let on: Vec<&str> = rigs
                .iter()
                .filter(|(_, a)| matches!(&*a.signal.borrow(), Signal::Switch(r) if r.redemption_id() == Some(rid(1))))
                .map(|(n, _)| *n)
                .collect();
            assert_eq!(on, want, "{pih} PiH");
        }
    }

    const ADDR: &str = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";

    fn home_router(ledger: Arc<RedemptionLedger>) -> Router {
        Router::new("default:3333", ledger).with_home_pools(HomeConfig::default())
    }

    #[test]
    fn address_miner_idles_on_its_home_pool() {
        let router = home_router(Arc::new(RedemptionLedger::new()));
        let auth = serde_json::json!([format!("{ADDR}.bitaxe"), "x"]);
        let a = router.assign_with(ConnectionId::next(), Some(&auth));
        assert_eq!(
            a.route,
            Route::Home {
                upstream: crate::home::DEFAULT_SOLO_UPSTREAM.into(),
                worker_name: format!("{ADDR}.bitaxe"),
                worker_password: "x".into(),
            }
        );
        assert_eq!(router.current(a.conn), None);
        // No authorize yet (or a plain account): the default pool.
        let b = router.assign_with(ConnectionId::next(), None);
        assert_eq!(b.route.upstream(), "default:3333");
        let c = router.assign_with(
            ConnectionId::next(),
            Some(&serde_json::json!(["asherp.rig", "x"])),
        );
        assert_eq!(c.route.upstream(), "default:3333");
    }

    #[test]
    fn home_miner_is_borrowed_then_sent_home() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = home_router(ledger.clone());
        let auth = serde_json::json!([ADDR, "x"]);
        let a = router.assign_with(ConnectionId::next(), Some(&auth));

        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        assert_eq!(router.reconcile(), 1);
        let target = switch_target(&a);
        assert_eq!(target.redemption_id(), Some(rid(1)));
        router.switched(a.conn, target);

        router.observe_share(a.conn, 4.0, Some(rid(1)));
        router.observe_share(a.conn, 4.0, None);
        ledger.credit_share(&rid(1), 1e9).unwrap();
        assert_eq!(router.reconcile(), 1);
        let back = switch_target(&a);
        assert!(matches!(back, Route::Home { .. }), "{back:?}");

        let s = router.suppliers();
        assert_eq!(s[0].supplier, ADDR);
        assert_eq!(s[0].delivered_hashes, 4.0 * 4_294_967_296.0);
    }

    #[test]
    fn unreachable_redeemer_falls_back_home() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = home_router(ledger.clone());
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        let a = router.assign_with(ConnectionId::next(), Some(&serde_json::json!([ADDR, "x"])));
        assert_eq!(a.route.redemption_id(), Some(rid(1)));
        let r = router.fail_over(a.conn, "dial: refused");
        assert!(matches!(r, Route::Home { .. }), "{r:?}");
    }

    #[test]
    fn late_authorize_sets_home_for_next_idle() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = home_router(ledger.clone());
        let a = router.assign_with(ConnectionId::next(), None);
        router.identify(a.conn, &serde_json::json!([ADDR, "x"]));
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        assert_eq!(router.reconcile(), 1);
        router.switched(a.conn, switch_target(&a));
        ledger.credit_share(&rid(1), 1e9).unwrap();
        assert_eq!(router.reconcile(), 1);
        assert!(matches!(switch_target(&a), Route::Home { .. }));
        assert_eq!(router.suppliers()[0].supplier, ADDR);
    }

    fn operator_router(ledger: Arc<RedemptionLedger>) -> Router {
        Router::new("default:3333", ledger).with_home_pools(HomeConfig {
            operator_worker: Some("hashu".into()),
            operator_secret_sha256: Some(crate::suppliers::secret_hash("op")),
            ..HomeConfig::default()
        })
    }

    /// A rig closed because it couldn't move to an order in place comes
    /// back on that order, even before its authorize says who it is (it
    /// may wait for the subscribe answer), so it is not put on the default
    /// pool and closed again.
    #[test]
    fn a_rig_closed_for_an_order_reconnects_onto_it() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = operator_router(ledger.clone());
        let ip: std::net::IpAddr = "203.0.113.7".parse().unwrap();
        let auth = serde_json::json!(["hashu.mrr1", "pw=op"]);
        let a = router.assign_with(ConnectionId::next(), Some(&auth));
        router.peer(a.conn, ip, false);
        assert_eq!(a.route.redemption_id(), None);
        assert!(!router.expects_reconnects());
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        assert_eq!(router.reconcile(), 1);
        let target = switch_target(&a);
        // A move to the default pool needs no redirect.
        router.reconnecting_to(a.conn, &router.idle_route(None));
        assert!(!router.expects_reconnects());
        router.reconnecting_to(a.conn, &target);
        router.release(a.conn);
        assert!(router.expects_reconnects());

        // Another rig from elsewhere, not identified yet: default pool.
        let other = ConnectionId::next();
        router.peer(other, "198.51.100.1".parse().unwrap(), false);
        assert_eq!(router.assign_with(other, None).route.redemption_id(), None);

        // A relay resuming a rig of that name (a deploy, say) leaves it
        // where it would go anyway and keeps the redirect.
        let r = ConnectionId::next();
        router.peer(r, ip, false);
        let resumed = router.assign_resuming(r, None, true);
        assert_eq!(resumed.route.redemption_id(), None);
        router.release(r);
        assert!(router.expects_reconnects());

        // The fresh connection, authorize not here yet, recognised by its
        // address: straight onto the order, still one of Hashu's rigs.
        let b = ConnectionId::next();
        router.peer(b, ip, false);
        let back = router.assign_with(b, None);
        assert_eq!(back.route, target);
        assert_eq!(router.lock().conns[&b].serves, Serves::Operator);
        assert!(!router.expects_reconnects());
        // Only once.
        let c = ConnectionId::next();
        router.peer(c, ip, false);
        assert_eq!(router.assign_with(c, None).route.redemption_id(), None);
    }

    /// Rentals all authorize as one worker from one address: each closed
    /// connection leaves one redirect, and each reconnect takes one.
    #[test]
    fn rigs_sharing_a_worker_each_take_one_redirect() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = operator_router(ledger.clone());
        let ip: std::net::IpAddr = "203.0.113.7".parse().unwrap();
        let auth = serde_json::json!(["hashu.mrr", "pw=op"]);
        let rigs: Vec<_> = (0..3)
            .map(|_| {
                let a = router.assign_with(ConnectionId::next(), Some(&auth));
                router.peer(a.conn, ip, false);
                a
            })
            .collect();
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        assert_eq!(router.reconcile(), 3);
        let target = switch_target(&rigs[0]);
        for a in &rigs {
            router.reconnecting_to(a.conn, &target);
            router.release(a.conn);
        }
        // Three come back, some before their authorize: all onto the order.
        for auth in [None, Some(&auth), None] {
            let c = ConnectionId::next();
            router.peer(c, ip, false);
            assert_eq!(router.assign_with(c, auth).route, target);
        }
        assert!(!router.expects_reconnects());
    }

    #[test]
    fn a_redirect_goes_by_rig_label_first_and_expires() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = operator_router(ledger.clone());
        let ip: std::net::IpAddr = "203.0.113.7".parse().unwrap();
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        let a = router.assign_with(
            ConnectionId::next(),
            Some(&serde_json::json!(["hashu.mrr1", "pw=op"])),
        );
        router.peer(a.conn, ip, false);
        let target = a.route.clone();
        assert_eq!(target.redemption_id(), Some(rid(1)));
        router.reconnecting_to(a.conn, &target);
        router.release(a.conn);
        // Same address, another rig: not this redirect.
        let b = ConnectionId::next();
        router.peer(b, ip, false);
        let unknown = serde_json::json!(["someone.else", "x"]);
        assert_eq!(
            router.assign_with(b, Some(&unknown)).route.redemption_id(),
            None
        );
        assert!(router.expects_reconnects());
        // Too late: ignored and dropped.
        router.lock().redirects[0].at -= RETURN_WINDOW;
        assert!(!router.expects_reconnects());
        let c = ConnectionId::next();
        router.peer(c, ip, false);
        assert_eq!(router.assign_with(c, None).route.redemption_id(), None);
        assert!(router.lock().redirects.is_empty());
        // A connection the router no longer knows, or one with neither a
        // label nor an address, leaves none.
        router.release(c);
        router.reconnecting_to(c, &target);
        let d = router.assign_with(ConnectionId::next(), None);
        router.reconnecting_to(d.conn, &target);
        assert!(router.lock().redirects.is_empty());
    }

    #[test]
    fn only_hashus_rigs_are_borrowed_with_an_operator_worker() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = operator_router(ledger.clone());
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");

        let op = router.assign_with(
            ConnectionId::next(),
            Some(&serde_json::json!(["hashu.mrr1", "pw=op"])),
        );
        assert_eq!(op.route.redemption_id(), Some(rid(1)));

        let home = router.assign_with(ConnectionId::next(), Some(&serde_json::json!([ADDR, "x"])));
        assert!(matches!(home.route, Route::Home { .. }), "{:?}", home.route);
        // Not yet identified: not borrowed either.
        let unknown = router.assign_with(ConnectionId::next(), None);
        assert_eq!(unknown.route.upstream(), "default:3333");
        assert_eq!(unknown.route.redemption_id(), None);

        open(&ledger, 2, "stratum+tcp://bob:3333", "bob.w");
        // The new order goes to nobody else: home and unknown stay put.
        router.reconcile();
        assert_eq!(*home.signal.borrow(), Signal::Stay);
        assert_eq!(*unknown.signal.borrow(), Signal::Stay);
    }

    #[test]
    fn late_identified_home_miner_is_not_kept_on_an_order() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router =
            Router::new("default:3333", ledger.clone()).with_home_pools(HomeConfig::default());
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        let a = router.assign_with(ConnectionId::next(), None);
        assert_eq!(a.route.redemption_id(), Some(rid(1)));
        // Turning the operator rule on is a restart, so model it on a
        // fresh router: an unidentified rig there isn't borrowed.
        let r2 = operator_router(ledger.clone());
        let b = r2.assign_with(ConnectionId::next(), None);
        assert_eq!(b.route.redemption_id(), None);
        r2.identify(b.conn, &serde_json::json!(["hashu.mrr2", "pw=op"]));
        assert_eq!(r2.reconcile(), 1);
        assert_eq!(switch_target(&b).redemption_id(), Some(rid(1)));
    }

    #[test]
    fn account_users_without_a_home_idle_on_the_default_pool() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = operator_router(ledger.clone());
        assert_eq!(router.refusal(&serde_json::json!(["bob.rig1", "x"])), None);
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        let bob = rig(&router, "bob.rig1", "x");
        assert_eq!(
            bob.route,
            Route::Default {
                upstream: "default:3333".into(),
                account: None
            },
            "a stranger idles on the default pool and is never borrowed"
        );
        // Only with no default pool at all is it refused.
        let nowhere = Router::new("", ledger).with_home_pools(HomeConfig::default());
        assert_eq!(
            nowhere.refusal(&serde_json::json!(["bob.rig1", "x"])),
            Some(crate::home::REFUSE_NO_HOME.to_string())
        );
        assert_eq!(nowhere.refusal(&serde_json::json!([ADDR, "x"])), None);
        assert_eq!(
            router.refusal(&serde_json::json!(["hashu.mrr1", "pw=op"])),
            None
        );
        assert_eq!(router.refusal(&serde_json::json!([ADDR, "x"])), None);
        assert_eq!(
            router.refusal(&serde_json::json!([
                "bob.rig1",
                "pool=public-pool.io:21496"
            ])),
            None
        );
        let open_router = home_router(Arc::new(RedemptionLedger::new()));
        assert_eq!(
            open_router.refusal(&serde_json::json!(["bob.rig1", "x"])),
            None
        );
    }

    fn supplier_router(ledger: Arc<RedemptionLedger>) -> Router {
        Router::new("default:3333", ledger)
            .with_home_pools(HomeConfig {
                operator_worker: Some("hashu".into()),
                operator_secret_sha256: Some(crate::suppliers::secret_hash("op")),
                ..HomeConfig::default()
            })
            .with_suppliers(Arc::new(SupplierRegistry::from_secrets([
                ("alice", "a-secret"),
                ("bob", "b-secret"),
            ])))
    }

    fn open_for(ledger: &RedemptionLedger, n: u8, supplier: Option<&str>) {
        ledger
            .open(
                Redemption::new(
                    rid(n),
                    1,
                    format!("stratum+tcp://buyer{n}:3333"),
                    format!("buyer{n}.w"),
                )
                .with_supplier(supplier.map(str::to_string)),
            )
            .unwrap();
    }

    fn rig(router: &Router, user: &str, pw: &str) -> Assignment {
        router.assign_with(ConnectionId::next(), Some(&serde_json::json!([user, pw])))
    }

    #[test]
    fn shared_mine_miners_fill_the_operators_orders_under_their_name() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = Router::new("default:3333", ledger.clone())
            .with_home_pools(HomeConfig {
                operator_worker: Some("hashu".into()),
                operator_secret_sha256: Some(crate::suppliers::secret_hash("op")),
                ..HomeConfig::default()
            })
            .with_suppliers(Arc::new(
                SupplierRegistry::from_secrets([("alice", "a-secret"), ("bob", "b-secret")])
                    .with_shared(["alice", "nobody"]),
            ));
        assert!(router.registry().is_shared("alice"));
        assert!(!router.registry().is_shared("bob"));
        open_for(&ledger, 1, Some("bob"));
        open_for(&ledger, 2, None);
        let alice = rig(&router, "alice.rig1", "pw=a-secret");
        let bob = rig(&router, "bob.rig1", "pw=b-secret");
        // Alice fills the operator's order; Bob only his own mine's.
        assert_eq!(alice.route.redemption_id(), Some(rid(2)));
        assert_eq!(bob.route.redemption_id(), Some(rid(1)));
        let b: &dyn RedemptionBinding = &router;
        assert_eq!(b.miner_of(alice.conn).as_deref(), Some("alice"));
        // Her hashrate is hers, not the operator's.
        warm(&router, alice.conn, 2.0, Instant::now());
        assert_eq!(router.operator_hashrate(), 0.0);
        assert!(router.operator_rig_rates().is_empty());
        let rates = router.shared_miner_rates();
        assert_eq!(rates.len(), 1);
        assert_eq!(rates[0].0, "alice");
        assert!((rates[0].1 / TH - 2.0).abs() < 0.2, "{rates:?}");
        let s = router.suppliers();
        assert!(s.iter().any(|v| v.supplier == "alice" && v.verified));
    }

    #[test]
    fn a_rigs_miner_is_its_supplier_key() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = supplier_router(ledger.clone());
        let alice = rig(
            &router,
            "alice.rig1",
            "pw=a-secret,pool=public-pool.io:21496",
        );
        let other = rig(&router, "carol.rig2", "x");
        let b: &dyn RedemptionBinding = &router;
        assert_eq!(b.miner_of(alice.conn).as_deref(), Some("alice"));
        assert_eq!(b.miner_of(other.conn).as_deref(), Some("carol"));
        assert_eq!(b.miner_of(ConnectionId::next()), None);
    }

    #[test]
    fn orders_only_go_to_their_own_suppliers_rigs() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = supplier_router(ledger.clone());
        open_for(&ledger, 1, Some("alice"));
        open_for(&ledger, 2, None);

        let home = "pw=a-secret,pool=public-pool.io:21496";
        let alice = rig(&router, "alice.rig1", home);
        assert_eq!(alice.route.redemption_id(), Some(rid(1)));
        let bob = rig(&router, "bob.rig1", "pw=b-secret,pool=public-pool.io:21496");
        assert!(matches!(bob.route, Route::Home { .. }), "{:?}", bob.route);
        let op = rig(&router, "hashu.mrr1", "pw=op");
        assert_eq!(op.route.redemption_id(), Some(rid(2)));
        // A second order from Alice goes to her next rig, in parallel.
        open_for(&ledger, 3, Some("alice"));
        let alice2 = rig(&router, "alice.rig2", home);
        assert_eq!(alice2.route.redemption_id(), Some(rid(3)));
        // Bob's home pool password never carries pw=.
        if let Route::Home {
            worker_password, ..
        } = &bob.route
        {
            assert!(!worker_password.contains("pw="));
        }
    }

    #[test]
    fn delivery_worker_keeps_a_typed_label_else_adds_the_mint_host() {
        let h = Some("mint.hashu.io");
        // A bare account gets the mint's host as its label.
        assert_eq!(delivery_worker("bc1qabc", h), "bc1qabc.mint.hashu.io");
        assert_eq!(
            delivery_worker(" acct ", Some("alice.hashu.io")),
            "acct.alice.hashu.io"
        );
        // A typed label wins.
        assert_eq!(delivery_worker("bc1qabc.hashu", h), "bc1qabc.hashu");
        assert_eq!(delivery_worker(" acct.rig.7 ", h), "acct.rig.7");
        assert_eq!(
            delivery_worker("bc1qabc.mint.hashu.io", h),
            "bc1qabc.mint.hashu.io"
        );
        // Rigly Block Party: Rigly's address, then the payout address.
        let rigly = "3Gk1GfP3bHA6M2ZzK5mHdqbWN1iNsqAenH.bc1qxy2kgdygjrsqtzq2n0yrf2493p83kkfjhx0wlh";
        assert_eq!(delivery_worker(rigly, h), rigly);
        // No host, an email or Lightning address, or nothing: as typed.
        assert_eq!(delivery_worker("bc1qabc", None), "bc1qabc");
        assert_eq!(delivery_worker("bc1qabc", Some(" ")), "bc1qabc");
        assert_eq!(delivery_worker("me@getalby.com", h), "me@getalby.com");
        assert_eq!(delivery_worker("me@x", h), "me@x");
        assert_eq!(delivery_worker(" ", h), "");
        assert_eq!(delivery_worker(".x", h), ".x");
    }

    #[test]
    fn redeemers_see_the_mint_host_and_idle_rigs_keep_their_name() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = supplier_router(ledger.clone()).with_mint_hosts(MintHosts {
            operator: Some("mint.hashu.io".into()),
            suppliers: Some("hashu.io".into()),
        });
        // Buyers who typed only their account: the mint's host is the label.
        let open_bare = |n: u8, supplier: Option<&str>| {
            ledger
                .open(
                    Redemption::new(
                        rid(n),
                        1,
                        format!("stratum+tcp://buyer{n}:3333"),
                        format!("buyer{n}"),
                    )
                    .with_supplier(supplier.map(str::to_string)),
                )
                .unwrap();
        };
        open_bare(1, Some("alice"));
        open_bare(2, None);
        let worker = |a: &Assignment| a.route.credentials().map(|(w, _)| w.to_string());

        // Alice's rig fills Alice's order: Bob's pool sees alice.hashu.io.
        let alice = rig(&router, "alice.rig1", "pw=a-secret");
        assert_eq!(alice.route.redemption_id(), Some(rid(1)));
        assert_eq!(worker(&alice).as_deref(), Some("buyer1.alice.hashu.io"));
        let line =
            r#"{"id":4,"method":"mining.submit","params":["alice.rig1","j","00","00","00"]}"#;
        let out: Value =
            serde_json::from_str(&alice.route.rewrite_miner_line(line).unwrap()).unwrap();
        assert_eq!(out["params"][0], "buyer1.alice.hashu.io");

        // Hashu's own rig fills the operator mint's order.
        let op = rig(&router, "hashu.mrr1", "pw=op");
        assert_eq!(op.route.redemption_id(), Some(rid(2)));
        assert_eq!(worker(&op).as_deref(), Some("buyer2.mint.hashu.io"));

        // Bob has no order: his rig idles on the default pool under its
        // own name, its pw= taken out.
        let idle = rig(&router, "bob.rig1", "pw=b-secret");
        assert!(
            matches!(idle.route, Route::Default { .. }),
            "{:?}",
            idle.route
        );
        let auth = r#"{"id":2,"method":"mining.authorize","params":["bob.rig1","pw=b-secret"]}"#;
        let out: Value =
            serde_json::from_str(&idle.route.rewrite_miner_line(auth).unwrap()).unwrap();
        assert_eq!(out["params"][0], "bob.rig1");
        assert!(!out["params"][1].as_str().unwrap_or("").contains("pw="));
    }

    #[test]
    fn spare_supplier_rigs_join_an_open_order() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = supplier_router(ledger.clone());
        open_for(&ledger, 1, Some("alice"));
        let home = "pw=a-secret,pool=public-pool.io:21496";
        let a = rig(&router, "alice.rig1", home);
        let b = rig(&router, "alice.rig2", home);
        assert_eq!(a.route.redemption_id(), Some(rid(1)));
        assert_eq!(
            b.route.redemption_id(),
            Some(rid(1)),
            "one invoice, several rigs"
        );
    }

    #[test]
    fn supplier_rigs_go_home_when_their_order_fills() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = supplier_router(ledger.clone());
        let a = rig(
            &router,
            "alice.rig1",
            "pw=a-secret,pool=public-pool.io:21496",
        );
        assert!(matches!(a.route, Route::Home { .. }));
        // Another supplier's or the operator's order never takes her rig.
        open_for(&ledger, 1, Some("bob"));
        open_for(&ledger, 2, None);
        assert_eq!(router.reconcile(), 0);
        open_for(&ledger, 3, Some("alice"));
        assert_eq!(router.reconcile(), 1);
        let t = switch_target(&a);
        assert_eq!(t.redemption_id(), Some(rid(3)));
        router.switched(a.conn, t);
        ledger.credit_share(&rid(3), 1e9).unwrap();
        assert_eq!(router.reconcile(), 1);
        assert!(matches!(switch_target(&a), Route::Home { .. }));
    }

    #[test]
    fn supplier_names_need_their_secret_and_a_home() {
        let router = supplier_router(Arc::new(RedemptionLedger::new()));
        let refuse = |u: &str, p: &str| router.refusal(&serde_json::json!([u, p]));
        assert_eq!(
            refuse("alice.rig1", "pw=a-secret,pool=public-pool.io:21496"),
            None
        );
        assert_eq!(
            refuse("alice.rig1", "pw=wrong,pool=public-pool.io:21496"),
            Some(format!("{REFUSE_WRONG_SECRET} alice"))
        );
        assert_eq!(
            refuse("alice.rig1", "pool=public-pool.io:21496"),
            Some(format!("{REFUSE_WRONG_SECRET} alice"))
        );
        // No home pool: it idles on the default pool like any rig.
        assert_eq!(refuse("alice.rig1", "pw=a-secret"), None);
    }

    fn secret_router(ledger: Arc<RedemptionLedger>) -> Router {
        Router::new("default:3333", ledger)
            .with_home_pools(HomeConfig {
                operator_secret_sha256: Some(crate::suppliers::secret_hash("op-secret")),
                ..HomeConfig::default()
            })
            .with_suppliers(Arc::new(SupplierRegistry::from_secrets([(
                "alice", "a-secret",
            )])))
    }

    #[test]
    fn operator_secret_makes_any_user_one_of_hashus_rigs() {
        let tb = "tb1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq.bitaxe1";
        // (user, password, borrowed for the operator's order?)
        let cases = [
            (tb, "pw=op-secret,pool=public-pool.io:21496", true),
            ("acct.hashu.bitaxe1", "pw=op-secret", true),
            // The operator secret wins even on a supplier's name.
            ("alice.rig9", "pw=op-secret", true),
            ("acct.hashu.bitaxe2", "pw=nope", false),
            ("acct.hashu.bitaxe3", "x", false),
            (tb, "pool=public-pool.io:21496", false),
        ];
        for (user, pw, borrowed) in cases {
            let ledger = Arc::new(RedemptionLedger::new());
            let router = secret_router(ledger.clone());
            open_for(&ledger, 1, None);
            assert_eq!(
                router.refusal(&serde_json::json!([user, pw])),
                None,
                "{user} {pw}"
            );
            let r = rig(&router, user, pw);
            assert_eq!(
                r.route.redemption_id().is_some(),
                borrowed,
                "{user} {pw}: {:?}",
                r.route
            );
        }
    }

    fn prefix_router(ledger: Arc<RedemptionLedger>, secret: Option<&str>) -> Router {
        Router::new("default:3333", ledger).with_home_pools(HomeConfig {
            operator_worker: Some("hashu".into()),
            operator_secret_sha256: secret.map(crate::suppliers::secret_hash),
            ..HomeConfig::off()
        })
    }

    #[test]
    fn a_rig_secret_set_at_runtime_applies_to_connected_rigs() {
        let ledger = Arc::new(RedemptionLedger::new());
        // The prefix alone: nobody is borrowed.
        let router = prefix_router(ledger.clone(), None);
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        let a = rig(&router, "hashu.bitaxe", "pw=new");
        assert_eq!(a.route.redemption_id(), None);
        // The operator sets the secret the rig already sends: it is
        // borrowed on the spot.
        router.set_operator_secret(Some(crate::suppliers::secret_hash("new")), true);
        assert_eq!(switch_target(&a).redemption_id(), Some(rid(1)));
        assert_eq!(router.rigs_on_previous_secret(), 0);
        assert_eq!(router.rig_naming()["secret"], true);
        // Cleared: no secret, the prefix closes the mine again.
        router.set_operator_secret(None, false);
        assert_eq!(router.home_config().operator_secret_sha256, None);
        let b = rig(&router, "hashu.mrr1", "pw=new");
        assert_eq!(b.route.redemption_id(), None);
    }

    #[test]
    fn rotating_the_rig_secret_keeps_old_rigs_until_they_reconnect() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = prefix_router(ledger.clone(), Some("old"));
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        let a = rig(&router, "hashu.bitaxe", "pw=old");
        assert_eq!(a.route.redemption_id(), Some(rid(1)));

        router.set_operator_secret(Some(crate::suppliers::secret_hash("new")), true);
        // Still Hashu's, and counted as on the old secret.
        assert_eq!(router.rigs_on_previous_secret(), 1);
        assert_eq!(router.rig_naming()["previous_secret_rigs"], 1);
        assert_eq!(*a.signal.borrow(), Signal::Stay);
        // A second rig may still join with the old one while it is kept.
        let b = rig(&router, "hashu.mrr1", "pw=old");
        assert_eq!(router.rigs_on_previous_secret(), 2);
        // Both come back with the new secret: the old one is dropped.
        router.release(a.conn);
        router.release(b.conn);
        assert_eq!(router.rigs_on_previous_secret(), 0);
        assert_eq!(router.home_config().operator_secret_previous_sha256, None);
        let late = rig(&router, "hashu.s19", "pw=old");
        assert_eq!(late.route.redemption_id(), None);
        let c = rig(&router, "hashu.bitaxe", "pw=new");
        assert_eq!(c.route.redemption_id(), Some(rid(1)));
    }

    #[test]
    fn dropping_the_old_rig_secret_at_once_moves_its_rigs_off() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = prefix_router(ledger.clone(), Some("leaked"));
        open(&ledger, 1, "stratum+tcp://alice:3333", "alice.w");
        let a = rig(&router, "hashu.bitaxe", "pw=leaked");
        assert_eq!(a.route.redemption_id(), Some(rid(1)));
        router.set_operator_secret(Some(crate::suppliers::secret_hash("fresh")), false);
        assert_eq!(router.rigs_on_previous_secret(), 0);
        // No longer Hashu's: off the order, and idle without the account.
        let to = switch_target(&a);
        assert_eq!(to.redemption_id(), None);
        assert!(matches!(to, Route::Default { account: None, .. }), "{to:?}");
        assert!(rig(&router, "hashu.x", "pw=leaked")
            .route
            .redemption_id()
            .is_none());
    }

    #[test]
    fn a_rig_named_as_a_redemptions_worker_is_never_borrowed() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = supplier_router(ledger.clone());
        open(&ledger, 1, "stratum+tcp://loop:3333", "hashu.loop");
        // The mine's own work coming back through the redemption's pool,
        // even with the operator's secret: it fills nothing.
        let back = rig(&router, "hashu.loop", "pw=op");
        assert_eq!(back.route.redemption_id(), None);
        assert_eq!(
            back.route,
            Route::Default {
                upstream: "default:3333".into(),
                account: None
            }
        );
        // Same for a supplier's verified name.
        open(&ledger, 2, "stratum+tcp://loop:3333", "alice.resold");
        let sup = rig(&router, "alice.resold", "pw=a-secret");
        assert_eq!(sup.route.redemption_id(), None);
        assert_eq!(router.supplier_hashrate("alice"), 0.0);
        // Another of Hashu's rigs is borrowed as usual.
        let op = rig(&router, "hashu.mrr1", "pw=op");
        assert!(op.route.redemption_id().is_some());
        // Learned late (authorize after placement), it is the same.
        let late = router.assign_with(ConnectionId::next(), None);
        router.identify(late.conn, &serde_json::json!(["hashu.loop", "pw=op"]));
        router.reconcile();
        assert_eq!(*late.signal.borrow(), Signal::Stay);
        // With no operator named every rig is borrowable, but not this one.
        let open_router = Router::new("default:3333", ledger.clone());
        let back = rig(&open_router, "hashu.loop", "x");
        assert_eq!(back.route.redemption_id(), None);
        assert!(rig(&open_router, "bob.rig", "x")
            .route
            .redemption_id()
            .is_some());
    }

    #[test]
    fn a_looped_worker_is_matched_with_the_mint_host_label() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = supplier_router(ledger.clone()).with_mint_hosts(MintHosts {
            operator: Some("mine.hashu.io".into()),
            suppliers: None,
        });
        open(&ledger, 1, "stratum+tcp://loop:3333", "acct");
        // The mine sends "acct.mine.hashu.io", so that is what comes back.
        let back = rig(&router, "acct.mine.hashu.io", "pw=op");
        assert_eq!(back.route.redemption_id(), None);
        assert!(rig(&router, "acct", "pw=op")
            .route
            .redemption_id()
            .is_some());
    }

    #[test]
    fn the_secret_not_the_name_decides_between_operator_and_supplier() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = supplier_router(ledger.clone()).with_suppliers(Arc::new(
            SupplierRegistry::from_secrets([("hashu", "squatter")]),
        ));
        assert_eq!(
            router.refusal(&serde_json::json!(["hashu.mrr1", "pw=op"])),
            None
        );
        open_for(&ledger, 1, None);
        open_for(&ledger, 2, Some("hashu"));
        let op = rig(&router, "hashu.mrr1", "pw=op");
        assert_eq!(op.route.redemption_id(), Some(rid(1)));
        // The supplier's secret makes it the supplier's rig, whatever the
        // operator's rigs are called.
        let sup = rig(&router, "hashu.mrr2", "pw=squatter");
        assert_eq!(sup.route.redemption_id(), Some(rid(2)));
    }

    #[test]
    fn supplier_hashrate_counts_only_verified_rigs() {
        let router = supplier_router(Arc::new(RedemptionLedger::new()));
        let a = rig(
            &router,
            "alice.rig1",
            "pw=a-secret,pool=public-pool.io:21496",
        );
        let fake = rig(&router, "alicex.rig1", "pool=public-pool.io:21496");
        warm(&router, a.conn, 1.0, Instant::now());
        warm(&router, fake.conn, 1.0, Instant::now());
        assert!(router.supplier_hashrate("alice") > 0.0);
        assert_eq!(router.supplier_hashrate("alicex"), 0.0);
        let v = router.suppliers();
        assert!(v.iter().any(|s| s.supplier == "alice" && s.verified));
        assert!(v.iter().any(|s| s.supplier == "alicex" && !s.verified));
    }

    #[test]
    fn operator_hashrate_skips_supplier_rigs() {
        let router = supplier_router(Arc::new(RedemptionLedger::new()));
        let a = rig(
            &router,
            "alice.rig1",
            "pw=a-secret,pool=public-pool.io:21496",
        );
        warm(&router, a.conn, 1.0, Instant::now());
        assert_eq!(router.operator_hashrate(), 0.0);
        let op = rig(&router, "hashu.bitaxe", "pw=op");
        warm(&router, op.conn, 1.0, Instant::now());
        assert!(router.operator_hashrate() > 0.0);
    }

    #[test]
    fn switch_mode_parses() {
        assert_eq!("seamless".parse::<SwitchMode>(), Ok(SwitchMode::Seamless));
        assert_eq!("Reconnect".parse::<SwitchMode>(), Ok(SwitchMode::Reconnect));
        assert!("bogus".parse::<SwitchMode>().is_err());
    }

    #[test]
    fn default_worker_puts_the_rigs_label_under_the_account() {
        assert_eq!(default_worker("hashu", "asherp.bitaxe"), "hashu.bitaxe");
        assert_eq!(default_worker(" hashu ", " bitaxe "), "hashu.bitaxe");
        assert_eq!(default_worker("hashu", "a.b.c"), "hashu.b.c");
        assert_eq!(default_worker("hashu", "asherp."), "hashu");
        assert_eq!(default_worker("hashu", ""), "hashu");
    }

    #[test]
    fn default_account_is_checked() {
        assert_eq!(check_default_account(None), Ok(None));
        assert_eq!(check_default_account(Some("  ")), Ok(None));
        assert_eq!(
            check_default_account(Some(" hashu ")),
            Ok(Some("hashu".into()))
        );
        for bad in ["a.b", "a b", "a,b", &"x".repeat(65)] {
            assert!(check_default_account(Some(bad)).is_err(), "{bad}");
        }
    }

    fn pool_with(account: Option<&str>) -> DefaultPool {
        DefaultPool {
            upstream: "default:3333".into(),
            account: account.map(str::to_string),
        }
    }

    #[test]
    fn default_route_with_an_account_renames_authorize_and_submit() {
        let r = Route::Default {
            upstream: "pool:3333".into(),
            account: Some("hashu".into()),
        };
        let auth = r#"{"id":2,"method":"mining.authorize","params":["asherp.bitaxe","pw=s,d=9"]}"#;
        let out: Value = serde_json::from_str(&r.rewrite_miner_line(auth).unwrap()).unwrap();
        assert_eq!(out["params"], serde_json::json!(["hashu.bitaxe", "d=9"]));
        let sub =
            r#"{"id":3,"method":"mining.submit","params":["asherp.bitaxe","j","00","5f","1"]}"#;
        let out: Value = serde_json::from_str(&r.rewrite_miner_line(sub).unwrap()).unwrap();
        assert_eq!(out["params"][0], "hashu.bitaxe");
        assert_eq!(out["params"][1], "j");
        // A password with nothing of the proxy's is left as sent.
        let plain = r#"{"id":2,"method":"mining.authorize","params":["asherp.bitaxe","x"]}"#;
        let out: Value = serde_json::from_str(&r.rewrite_miner_line(plain).unwrap()).unwrap();
        assert_eq!(out["params"], serde_json::json!(["hashu.bitaxe", "x"]));
        let other = r#"{"id":1,"method":"mining.subscribe","params":[]}"#;
        assert_eq!(r.rewrite_miner_line(other), None);
        assert_eq!(r.rewrite_miner_line("not json"), None);
        // On a switch the saved authorize is replayed the same way.
        assert_eq!(
            r.passthrough_authorize(&serde_json::json!(["asherp.bitaxe", "pw=s"])),
            serde_json::json!(["hashu.bitaxe", "x"])
        );
        let plain = Route::Default {
            upstream: "pool:3333".into(),
            account: None,
        };
        assert_eq!(
            plain.passthrough_authorize(&serde_json::json!(["asherp.bitaxe", "pw=s"])),
            serde_json::json!(["asherp.bitaxe", "x"])
        );
    }

    #[test]
    fn only_the_operators_rigs_take_the_default_account() {
        let router = secret_router(Arc::new(RedemptionLedger::new()));
        router.set_default_pool(pool_with(Some("hashu")));
        let account = |a: &Assignment| match &a.route {
            Route::Default { account, .. } => account.clone(),
            r => panic!("expected the default pool, got {r:?}"),
        };
        let ours = rig(&router, "asherp.bitaxe", "pw=op-secret");
        assert_eq!(account(&ours), Some("hashu".into()));
        // A supplier's rig and a stranger keep their own names.
        assert_eq!(account(&rig(&router, "alice.rig1", "pw=a-secret")), None);
        assert_eq!(account(&rig(&router, "bob.rig1", "x")), None);
        // With no operator rigs named, every rig is the operator's.
        let open = Router::new("default:3333", Arc::new(RedemptionLedger::new()));
        open.set_default_pool(pool_with(Some("hashu")));
        assert_eq!(
            account(&open.assign(ConnectionId::next())),
            Some("hashu".into())
        );
    }

    #[test]
    fn operator_rigs_keep_the_account_rename_on_the_default_pool() {
        let router = operator_router(Arc::new(RedemptionLedger::new()));
        router.set_default_pool(pool_with(Some("acct")));
        let r = rig(&router, "hashu.bitaxe", "pw=op");
        let line = r#"{"id":2,"method":"mining.authorize","params":["hashu.bitaxe","x"]}"#;
        let out: Value = serde_json::from_str(&r.route.rewrite_miner_line(line).unwrap()).unwrap();
        assert_eq!(out["params"][0], "acct.bitaxe");
    }

    #[test]
    fn changing_the_default_pool_moves_idle_rigs_without_touching_them() {
        let ledger = Arc::new(RedemptionLedger::new());
        let router = secret_router(ledger.clone());
        let ours = rig(&router, "asherp.bitaxe", "pw=op-secret");
        let stranger = rig(&router, "bob.rig1", "x");
        let home = rig(
            &router,
            "asherp.nerd",
            "pw=op-secret,pool=public-pool.io:21496",
        );
        assert_eq!(router.reconcile(), 0, "nothing changed yet");

        router.set_default_pool(DefaultPool {
            upstream: "tls://new:4333".into(),
            account: Some("hashu".into()),
        });
        assert_eq!(router.default_upstream(), "tls://new:4333");
        assert_eq!(router.default_pool().account.as_deref(), Some("hashu"));
        // Ours and the stranger move to the new pool; the home rig stays.
        assert_eq!(router.reconcile(), 2);
        assert_eq!(
            switch_target(&ours),
            Route::Default {
                upstream: "tls://new:4333".into(),
                account: Some("hashu".into()),
            }
        );
        assert_eq!(
            switch_target(&stranger),
            Route::Default {
                upstream: "tls://new:4333".into(),
                account: None,
            }
        );
        assert_eq!(*home.signal.borrow(), Signal::Stay);
        router.switched(ours.conn, switch_target(&ours));
        router.switched(stranger.conn, switch_target(&stranger));
        assert_eq!(router.reconcile(), 0, "settled");
        // Setting the same pool again changes nothing.
        router.set_default_pool(router.default_pool());
        assert_eq!(router.reconcile(), 0);

        // The operator's rigs still fill orders (the home rig too).
        open_for(&ledger, 1, None);
        assert_eq!(router.reconcile(), 2);
        assert_eq!(switch_target(&ours).redemption_id(), Some(rid(1)));
    }

    #[test]
    fn a_rig_identified_late_takes_the_account() {
        let router = secret_router(Arc::new(RedemptionLedger::new()));
        router.set_default_pool(pool_with(Some("hashu")));
        let a = router.assign_with(ConnectionId::next(), None);
        assert_eq!(
            a.route,
            Route::Default {
                upstream: "default:3333".into(),
                account: None,
            }
        );
        router.identify(
            a.conn,
            &serde_json::json!(["asherp.bitaxe", "pw=op-secret"]),
        );
        assert_eq!(router.reconcile(), 1);
        assert_eq!(
            switch_target(&a),
            Route::Default {
                upstream: "default:3333".into(),
                account: Some("hashu".into()),
            }
        );
    }
}
