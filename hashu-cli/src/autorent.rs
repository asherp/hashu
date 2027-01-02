//! Automatic MiningRigRentals renting (see `hashu_mint::autorent`).
//!
//! Every few minutes, once an MRR key is connected, it reads MRR's public
//! rig listing, the redeemed work still waiting and the mine's sale price,
//! and proposes rentals. A proposal is rented when the operator confirms it
//! ([`AutoRent::rent`]), or right away with Auto purchase on. Each rental
//! mines into the pool set here (the mine's own Stratum) under the worker
//! `<user>.<spell name>`, e.g. `hashu.mrr-accio-lumos` (`crate::rig_names`).
//! Settings, rentals and the log are saved to `autorent.json`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hashu_mint::autorent::{self, Entry, ListedRig, Outcome, Rental, Settings, State};
use hashu_mint::capacity::now_ms;
use hashu_mint::oracle::mrr::{MrrAccount, MrrClient, NewRental, RentalRecord};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// How often it plans.
pub const EVERY: Duration = Duration::from_secs(300);
/// How often the loop looks for a redemption opened since the last backlog
/// check. Several opening within it share one pass.
pub const POLL: Duration = Duration::from_secs(60);
/// Listing pages read per pass (100 rigs each).
const PAGES: usize = 3;
/// Log entries the status shows.
const SHOWN: usize = 60;
/// Auto purchase waits this long after MRR refuses a rental.
pub const PAUSE_MS: u64 = 30 * 60_000;
/// Finished rentals read from MRR per pass.
const HISTORY: u32 = 25;
/// Sizes read one doubling band at a time, up to this many TH/s (1, 2, 4 …
/// 2,048: 12 small queries a pass, well under MRR's rate limits).
const SIZED_TO_THS: f64 = 2_048.0;
/// Slack on the price cap sent to MRR, for rounding between units.
const PRICE_SLACK: f64 = 1.01;

/// A spell name not in `taken`, e.g. `mrr-accio-lumos` (`crate::rig_names`).
pub fn worker_name(taken: &HashSet<String>) -> String {
    crate::rig_names::pick("mrr", taken)
}

/// How far a rental check replays the router's rules.
const REPLAY_FOR_S: f64 = 72.0 * 3_600.0;
/// Most passes per replay.
const REPLAY_STEPS: usize = 20_000;

/// [`autorent::Replayer`] on the router's rules ([`hashu_proxy::eta`]).
pub fn replay(orders: &[autorent::OpenOrder], rigs: &[autorent::PlanRig]) -> Vec<Option<f64>> {
    let o = orders
        .iter()
        .map(|o| hashu_proxy::eta::SimOrder {
            size: o.size,
            remaining: o.remaining,
            rate_cap: o.rate_cap,
            waited: o.waited_s,
            routable: o.routable,
        })
        .collect();
    let r = rigs
        .iter()
        .map(|r| {
            (
                hashu_proxy::eta::SimRig {
                    on: r.on,
                    rate: r.rate,
                },
                r.from_s,
                r.until_s,
            )
        })
        .collect();
    hashu_proxy::eta::finish_times_windowed(o, r, REPLAY_FOR_S, REPLAY_STEPS).done
}

/// The router's open orders and rigs, for [`autorent::Inputs`].
pub fn plan_input(
    p: hashu_proxy::router::PlanInput,
) -> (Vec<autorent::OpenOrder>, Vec<autorent::LiveRig>) {
    let orders = p
        .orders
        .into_iter()
        .map(|(o, opened_ms)| autorent::OpenOrder {
            size: o.size,
            remaining: o.remaining,
            rate_cap: o.rate_cap,
            waited_s: o.waited,
            routable: o.routable,
            opened_ms,
        })
        .collect();
    let rigs = p
        .rigs
        .into_iter()
        .map(|(r, user)| autorent::LiveRig {
            rate: r.rate,
            on: r.on,
            user,
        })
        .collect();
    (orders, rigs)
}

/// Gives an MRR client for the connected key, if any.
pub type AccountFn = Arc<dyn Fn() -> Option<MrrAccount> + Send + Sync>;
/// Gives the worker prefix rentals use until one is saved (the operator's
/// rig prefix or default pool account), if the mine has one.
pub type PrefixFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;
/// Whether the mine counts a rig using this Stratum password as its own
/// (the rentals' `pw=`, or the operator's rig secret).
pub type CountsFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;
/// The mine's connected rigs: authorize user, and whether it counts as
/// the mine's own.
pub type RigsFn = Arc<dyn Fn() -> Vec<(String, bool)> + Send + Sync>;
/// Bitcoin's hashprice now, msat per PiH, if the mine has a live one.
pub type HashpriceFn = Arc<dyn Fn() -> Option<f64> + Send + Sync>;

/// Where rentals send their hashrate. An empty field follows the mine's
/// own value ([`AutoRent::pool`]).
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Pool {
    /// `stratum+tcp://host:port`.
    pub url: String,
    /// Worker prefix; each rental mines as `<user>.<name>`.
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub pass: String,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool")
            .field("url", &self.url)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

impl Pool {
    /// Host and port of `url`.
    pub fn host_port(&self) -> Result<(String, u16), String> {
        let rest = self
            .url
            .trim()
            .strip_prefix("stratum+tcp://")
            .ok_or("the pool must be stratum+tcp://host:port")?;
        let (host, port) = rest
            .trim_end_matches('/')
            .rsplit_once(':')
            .ok_or("the pool needs a port")?;
        let port: u16 = port.parse().map_err(|_| "the pool port is not a number")?;
        if host.is_empty() || port == 0 {
            return Err("the pool must be stratum+tcp://host:port".into());
        }
        Ok((host.to_string(), port))
    }

    fn check(&self) -> Result<(), String> {
        self.host_port()?;
        let u = self.user.trim();
        if u.is_empty() || u.contains(char::is_whitespace) || u.contains('.') {
            return Err("the worker prefix must be one word, e.g. hashu".into());
        }
        Ok(())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    settings: Settings,
    #[serde(default)]
    state: State,
    #[serde(default)]
    pool: Option<Pool>,
    /// The password rentals send (`pw=<it>`) so the mine counts them as its
    /// own rigs. Made once, kept in this file (0600).
    #[serde(default)]
    rental_secret: Option<String>,
    /// Who placed each rental the mine made, by MRR rental id, oldest
    /// first (at most [`PLACED_KEEP`]).
    #[serde(default)]
    placed: Vec<(String, Placed)>,
    /// When the mine began recording [`Saved::placed`]. Rentals it didn't
    /// record that started after this were made on MRR by hand; older ones
    /// are unknown.
    #[serde(default)]
    placed_since_ms: Option<u64>,
}

/// Who placed a rental.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placed {
    /// Auto purchase rented it.
    Auto,
    /// The operator tapped Rent, or rented it on MRR.
    Manual,
}

/// Placements kept in `autorent.json` (well past the rentals shown).
const PLACED_KEEP: usize = 1_000;

#[derive(Debug, Default)]
struct Inner {
    saved: Saved,
    /// Rigs and time of the last listing read.
    listing: Option<(u64, usize)>,
    error: Option<String>,
    /// Proposals being rented now.
    busy: HashSet<String>,
    /// Auto purchase waits until then after a refusal.
    paused_until: Option<u64>,
    /// The account's rentals on MRR, running and finished, as last read.
    rentals: Vec<RentalRecord>,
    /// The last pass's inputs and listing, to plan again when settings
    /// change.
    last: Option<(autorent::Inputs, Vec<ListedRig>)>,
    /// The planned price by purchase size, from the last pass.
    curve: Option<autorent::PriceCurve>,
    /// Rental cost by size and finish target, from the last pass.
    surface: Option<autorent::PriceSurface>,
}

pub struct AutoRent {
    path: Option<PathBuf>,
    client: MrrClient,
    account: AccountFn,
    /// The pool shown until one is saved (the mine's Stratum address).
    default_pool_url: Option<String>,
    default_prefix: PrefixFn,
    counts: CountsFn,
    rigs: RigsFn,
    hashprice: HashpriceFn,
    rig_cost: HashpriceFn,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for AutoRent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutoRent").finish_non_exhaustive()
    }
}

/// How a running rental of the mine's, mining as `<prefix>.<worker>`,
/// reaches the mine now: `"counted"` (connected, one of the mine's own),
/// `"uncounted"` (connected with a password the mine doesn't count) or
/// `"offline"` (not connected).
fn link(rigs: &[(String, bool)], worker: &str) -> &'static str {
    let suffix = format!(".{worker}");
    let mut seen = false;
    for (user, counted) in rigs {
        if user.ends_with(&suffix) || user == worker {
            if *counted {
                return "counted";
            }
            seen = true;
        }
    }
    if seen {
        "uncounted"
    } else {
        "offline"
    }
}

impl AutoRent {
    /// Load `path` (missing = defaults: ask before each rental). `client`
    /// reads the listing, `account` rents.
    pub fn load(
        path: Option<PathBuf>,
        client: MrrClient,
        account: AccountFn,
        default_pool_url: Option<String>,
    ) -> anyhow::Result<Self> {
        let mut saved: Saved = match &path {
            Some(p) if p.exists() => {
                let text = std::fs::read_to_string(p)?;
                serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?
            }
            _ => Saved::default(),
        };
        let fresh = saved.rental_secret.is_none() || saved.placed_since_ms.is_none();
        if saved.rental_secret.is_none() {
            saved.rental_secret = Some(hex::encode(rand::random::<[u8; 16]>()));
        }
        if saved.placed_since_ms.is_none() {
            saved.placed_since_ms = Some(now_ms());
        }
        let me = Self {
            path,
            client,
            account,
            default_pool_url,
            default_prefix: Arc::new(|| None),
            counts: Arc::new(|_| true),
            rigs: Arc::new(Vec::new),
            hashprice: Arc::new(|| None),
            rig_cost: Arc::new(|| None),
            inner: Mutex::new(Inner {
                saved,
                ..Inner::default()
            }),
        };
        if fresh {
            me.save(&me.inner.lock().unwrap().saved)?;
        }
        Ok(me)
    }

    /// Where the worker prefix comes from until one is saved.
    pub fn with_default_prefix(mut self, f: PrefixFn) -> Self {
        self.default_prefix = f;
        self
    }

    /// How the mine tells its own rigs by password, and which rigs are
    /// connected: a typed password the mine wouldn't count is refused, and
    /// each running rental says whether it is mining here.
    pub fn with_rigs(mut self, counts: CountsFn, rigs: RigsFn) -> Self {
        self.counts = counts;
        self.rigs = rigs;
        self
    }

    /// Where the hashprice that values leftover rented time comes from.
    pub fn with_hashprice(mut self, f: HashpriceFn) -> Self {
        self.hashprice = f;
        self
    }

    /// What the running rentals cost per hash, msat per PiH: the price of
    /// hashes from rigs already here ([`autorent::own_price`]).
    pub fn with_rig_cost(mut self, f: HashpriceFn) -> Self {
        self.rig_cost = f;
        self
    }

    /// Work out the price surface for the last pass's inputs and listing,
    /// off the async threads (it plans once per cell).
    /// Timed from when that listing was read.
    pub async fn plan_surface(&self) {
        let (s, st, last, at) = {
            let g = self.inner.lock().unwrap();
            (
                g.saved.settings.clone(),
                g.saved.state.clone(),
                g.last.clone(),
                g.listing.map(|(at, _)| at),
            )
        };
        let (Some((inp, listing)), Some(now)) = (last, at) else {
            return;
        };
        let hp = (self.hashprice)();
        let rc = (self.rig_cost)();
        let surface = tokio::task::spawn_blocking(move || {
            autorent::price_surface(&s, &st, now, &inp, &listing, hp, rc)
        })
        .await
        .ok()
        .flatten();
        self.inner.lock().unwrap().surface = surface;
    }

    /// A typed password on the mine's own pool must be one the mine
    /// counts, or rentals mine uncounted.
    fn counted(&self, g: &Inner) -> Result<(), String> {
        let saved = g.saved.pool.clone().unwrap_or_default();
        if saved.pass.trim().is_empty() {
            return Ok(());
        }
        let p = self.pool(g);
        let own = self
            .default_pool_url
            .as_deref()
            .is_some_and(|d| d.trim().eq_ignore_ascii_case(p.url.trim()));
        if own && !(self.counts)(&p.pass) {
            return Err(
                "the mine won't count rentals with that password; leave it empty to use the mine's"
                    .into(),
            );
        }
        Ok(())
    }

    /// SHA-256 of the rentals' password, for the router to accept.
    pub fn rental_secret_sha256(&self) -> String {
        let g = self.inner.lock().unwrap();
        hashu_proxy::suppliers::secret_hash(g.saved.rental_secret.as_deref().unwrap_or_default())
    }

    /// The pool rentals use: each saved field, else the mine's own (its
    /// Stratum address, rig prefix and the rentals' password).
    fn pool(&self, g: &Inner) -> Pool {
        let saved = g.saved.pool.clone().unwrap_or_default();
        let or = |v: String, d: Option<String>| {
            if v.trim().is_empty() {
                d.unwrap_or_default()
            } else {
                v
            }
        };
        Pool {
            url: or(saved.url, self.default_pool_url.clone()),
            user: or(saved.user, (self.default_prefix)()),
            pass: or(
                saved.pass,
                g.saved.rental_secret.as_ref().map(|s| format!("pw={s}")),
            ),
        }
    }

    pub fn settings(&self) -> Settings {
        self.inner.lock().unwrap().saved.settings.clone()
    }

    fn save(&self, saved: &Saved) -> anyhow::Result<()> {
        let Some(p) = &self.path else { return Ok(()) };
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(saved)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Holds the pool password.
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, p)?;
        Ok(())
    }

    /// Change settings from a JSON object of the fields to change, and
    /// `pool: { url, user, pass? }` (no `pass` keeps the saved one).
    pub fn set(&self, patch: &Value) -> Result<Value, String> {
        let Some(patch) = patch.as_object() else {
            return Err("expected a JSON object".into());
        };
        let mut g = self.inner.lock().unwrap();
        let mut v = serde_json::to_value(&g.saved.settings).map_err(|e| e.to_string())?;
        let mut pool = g.saved.pool.clone();
        for (k, x) in patch {
            if k == "pool" {
                let o = x.as_object().ok_or("pool must be an object")?;
                let field = |n: &str| {
                    o.get(n)
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                };
                let old = pool.clone().unwrap_or_default();
                pool = Some(Pool {
                    url: field("url").unwrap_or(old.url),
                    user: field("user").unwrap_or(old.user),
                    pass: field("pass").unwrap_or(old.pass),
                });
                continue;
            }
            if v.get(k).is_none() {
                return Err(format!("unknown setting {k}"));
            }
            v[k] = x.clone();
        }
        let new: Settings = serde_json::from_value(v).map_err(|e| e.to_string())?;
        new.validate()?;
        let old_pool = std::mem::replace(&mut g.saved.pool, pool.clone());
        let usable = self.pool(&g).check().and_then(|()| self.counted(&g));
        g.saved.pool = old_pool;
        if pool != g.saved.pool {
            usable.clone()?;
        }
        if new.auto && !g.saved.settings.auto {
            usable.map_err(|e| format!("set the pool rentals mine into first: {e}"))?;
        }
        if new.auto {
            g.paused_until = None;
        }
        let changed = new != g.saved.settings;
        g.saved.settings = new;
        g.saved.pool = pool;
        self.save(&g.saved).map_err(|e| e.to_string())?;
        // Plan again now, so "To rent" follows the new settings without
        // waiting for the next pass.
        let last = g.last.clone().filter(|_| changed);
        drop(g);
        if let Some((inp, listing)) = last {
            self.tick(now_ms(), &inp, &listing);
        }
        Ok(self.status(now_ms()))
    }

    /// One planning pass with what the caller read. Returns the proposals.
    pub fn tick(&self, now: u64, inp: &autorent::Inputs, listing: &[ListedRig]) -> Vec<Entry> {
        let mut g = self.inner.lock().unwrap();
        let s = g.saved.settings.clone();
        let mut namer = worker_name;
        let out = autorent::step(&s, &mut g.saved.state, now, inp, listing, &mut namer);
        g.listing = Some((now, listing.len()));
        g.last = Some((inp.clone(), listing.to_vec()));
        g.error = None;
        if let Err(e) = self.save(&g.saved) {
            tracing::warn!(error = %e, "could not save autorent.json");
        }
        // The planned price replays a plan per size: outside the lock, so
        // quotes don't wait on it.
        let st = g.saved.state.clone();
        drop(g);
        let curve = autorent::price_curve(&s, &st, now, inp, listing);
        self.inner.lock().unwrap().curve = curve;
        out
    }

    /// The planned price for a purchase of `tih`, msat per PiH: the
    /// cheapest cell of its row in the price surface within Finish within
    /// (rent plus own rigs' hashes at the hashprice,
    /// [`autorent::PriceSurface::best_msat_per_pih`]). Past the surface's
    /// sizes, or with no priced cell, what the planner would pay per
    /// rented hash for it ([`autorent::price_curve`]). `None` without an
    /// MRR key, when the last pass failed or is two passes old, or when
    /// neither has a price.
    pub fn planned_msat_per_pih(&self, tih: f64, now: u64) -> Option<f64> {
        let g = self.inner.lock().unwrap();
        self.fresh_surface(&g, now)
            .and_then(|p| p.best_msat_per_pih(tih))
            .or_else(|| self.fresh_curve(&g, now)?.at(tih))
    }

    fn fresh_curve<'a>(&self, g: &'a Inner, now: u64) -> Option<&'a autorent::PriceCurve> {
        self.fresh(g, now)?;
        g.curve.as_ref().filter(|c| fresh_at(c.at_ms, now))
    }

    /// The price surface, unless the key is gone, the last pass failed or
    /// it is two passes old.
    fn fresh_surface<'a>(&self, g: &'a Inner, now: u64) -> Option<&'a autorent::PriceSurface> {
        self.fresh(g, now)?;
        g.surface.as_ref().filter(|c| fresh_at(c.at_ms, now))
    }

    fn fresh(&self, g: &Inner, _now: u64) -> Option<()> {
        ((self.account)().is_some() && g.error.is_none()).then_some(())
    }

    /// Whether a redemption opened since the last backlog check
    /// ([`autorent::State::new_order`]).
    pub fn new_order(&self, inp: &autorent::Inputs) -> bool {
        self.inner.lock().unwrap().saved.state.new_order(inp)
    }

    fn failed(&self, e: String) {
        self.inner.lock().unwrap().error = Some(e);
    }

    /// TiH the mine may sell against rentals the budget would still make
    /// ([`autorent::State::for_sale_tih`]): 0 without an MRR key, with
    /// Auto purchase off, while paused after a refusal, or when the last
    /// pass is two passes old or failed.
    pub fn for_sale_tih(&self, now: u64) -> f64 {
        let g = self.inner.lock().unwrap();
        self.for_sale_in(&g, now)
    }

    fn for_sale_in(&self, g: &Inner, now: u64) -> f64 {
        if (self.account)().is_none() {
            return 0.0;
        }
        if g.error.is_some() || g.paused_until.is_some_and(|t| t > now) {
            return 0.0;
        }
        g.saved
            .state
            .for_sale_tih(&g.saved.settings, now, 2 * EVERY.as_millis() as u64)
    }

    /// TH/s the budget would bring online ([`autorent::State::for_sale_ths`]),
    /// on top of the rigs mining now: 0 whenever [`Self::for_sale_tih`] is.
    pub fn for_sale_ths(&self, now: u64) -> f64 {
        let g = self.inner.lock().unwrap();
        if self.for_sale_in(&g, now) <= 0.0 {
            return 0.0;
        }
        g.saved
            .state
            .for_sale_ths(&g.saved.settings, now, 2 * EVERY.as_millis() as u64)
    }

    /// Seconds until a redemption of `tih` opened now is filled, counting
    /// the rentals the mine would make for it
    /// ([`autorent::PriceCurve::finish_s`]). `None` unless Auto purchase
    /// is on (only then does it rent without asking) and the curve is
    /// fresh, not paused, and covers `tih`.
    pub fn planned_finish_s(&self, tih: f64, now: u64) -> Option<f64> {
        let g = self.inner.lock().unwrap();
        if !g.saved.settings.auto || g.paused_until.is_some_and(|t| t > now) {
            return None;
        }
        self.fresh_curve(&g, now)?.finish_s(tih)
    }

    /// Rent proposal `worker` on MRR now: the operator confirmed it
    /// ([`Placed::Manual`]) or Auto purchase did ([`Placed::Auto`]).
    pub async fn rent(&self, worker: &str, by: Placed) -> Result<Value, String> {
        let now = now_ms();
        let (r, pool) = {
            let mut g = self.inner.lock().unwrap();
            let r = g.saved.state.rentable(&g.saved.settings, now, worker)?;
            let pool = self.pool(&g);
            pool.check()
                .map_err(|e| format!("set the pool rentals mine into first: {e}"))?;
            if !g.busy.insert(worker.to_string()) {
                return Err(format!("{worker} is being rented"));
            }
            (r, pool)
        };
        let res = self.rent_now(&r, &pool).await;
        {
            let mut g = self.inner.lock().unwrap();
            g.busy.remove(worker);
            let now = now_ms();
            let out = match res {
                Ok(done) => {
                    tracing::info!(
                        rental = ?done.mrr_id, rig = done.rig_id, ths = done.ths, hours = done.hours,
                        sats = done.cost_sats, worker = %done.worker, ?by, "rented an MRR rig"
                    );
                    if let Some(id) = &done.mrr_id {
                        let p = &mut g.saved.placed;
                        p.push((id.clone(), by));
                        if p.len() > PLACED_KEEP {
                            let drop = p.len() - PLACED_KEEP;
                            p.drain(..drop);
                        }
                    }
                    let done = g.saved.state.rented(now, done);
                    let s = g.saved.settings.clone();
                    g.saved.state.count_in_check(&s, &done);
                    Ok(())
                }
                Err(e) => {
                    tracing::warn!(error = %e, rig = r.rig_id, worker = %r.worker, "MRR did not rent");
                    g.saved.state.failed(now, &r, e.clone());
                    Err(e)
                }
            };
            if let Err(e) = self.save(&g.saved) {
                tracing::warn!(error = %e, "could not save autorent.json");
            }
            out?;
        }
        // Show the new rental in the list now, not at the next pass.
        if let Some(acct) = (self.account)() {
            self.read_rentals(&acct).await;
        }
        Ok(self.status(now_ms()))
    }

    async fn rent_now(&self, r: &Rental, pool: &Pool) -> Result<Rental, String> {
        let acct = (self.account)().ok_or("connect an MRR key first")?;
        let (host, port) = pool.host_port()?;
        let order = NewRental {
            rig_id: r.rig_id,
            hours: r.hours,
            max_btc_per_th_day: r.sats_per_th_day * PRICE_SLACK / 1e8,
            name: r.worker.clone(),
            host,
            port,
            user: format!("{}.{}", pool.user.trim(), r.worker),
            pass: pool.pass.clone(),
        };
        let done = acct.rent(&order).await.map_err(|e| e.to_string())?;
        let fee = 1.0 + self.settings().fee_bps as f64 / 10_000.0;
        let mut out = r.clone();
        if let Some(paid) = done.paid_btc {
            // Rounded first so float noise does not add a sat.
            out.cost_sats = ((paid * 1e8 * fee * 1e6).round() / 1e6).ceil() as u64;
        }
        out.mrr_id = Some(done.id);
        out.pool_id = Some(done.pool_id);
        out.profile_id = Some(done.profile_id);
        Ok(out)
    }

    /// What the operator page shows.
    pub fn status(&self, now: u64) -> Value {
        self.status_with(now, false)
    }

    /// [`Self::status`]; with `reveal`, the pool password too (for the
    /// signed-in operator's "show").
    pub fn status_with(&self, now: u64, reveal: bool) -> Value {
        let g = self.inner.lock().unwrap();
        let (s, st) = (&g.saved.settings, &g.saved.state);
        let running: Vec<_> = st.running(now).cloned().collect();
        let log: Vec<&Entry> = st.log.iter().rev().take(SHOWN).collect();
        let saved = g.saved.pool.clone().unwrap_or_default();
        let p = self.pool(&g);
        let mut pool = json!({
            "url": p.url,
            "user": p.user,
            "default_url": self.default_pool_url,
            "default_user": (self.default_prefix)(),
            // Fields that follow the mine's own value.
            "url_auto": saved.url.trim().is_empty(),
            "user_auto": saved.user.trim().is_empty(),
            "pass_auto": saved.pass.trim().is_empty(),
            "pass_set": !p.pass.is_empty(),
            // Ready to rent: no "Save pool" needed.
            "ready": p.check().is_ok(),
            "saved": g.saved.pool.is_some(),
        });
        if reveal {
            pool["pass"] = json!(p.pass);
        }
        json!({
            "settings": s,
            // The shortest finish_within_hours the planner accepts.
            "min_finish_within_hours": autorent::min_finish_within_hours(),
            "pool": pool,
            "has_key": (self.account)().is_some(),
            "now_ms": now,
            "proposals": st.proposals,
            "renting": g.busy,
            "running": running,
            "running_ths": running.iter().map(|r| r.ths).sum::<f64>(),
            "spent_24h_sats": st.spent_24h(now),
            // What the unspent budget would rent, and the part of it for
            // sale now (0 with Auto purchase off).
            "for_sale": st.for_sale,
            "for_sale_tih": self.for_sale_in(&g, now),
            // Planned price by purchase size (null when stale).
            "price_curve": self.fresh_curve(&g, now),
            // Rental cost by size and finish target (null when stale).
            "price_surface": self.fresh_surface(&g, now),
            "base_ths": st.base_ths,
            "lane_ths": st.lane_ths,
            "last_check": st.last_check,
            "next_check_ms": st.next_check_ms(s),
            "listing": g.listing.map(|(at, n)| json!({ "at_ms": at, "rigs": n })),
            "error": g.error,
            "paused_until_ms": g.paused_until.filter(|t| *t > now),
            "log": log,
            "rentals": self.rentals_json(&g, now),
        })
    }

    /// The account's rentals, running first, then finished, newest first;
    /// the mine's own carry their worker name and purpose.
    fn rentals_json(&self, g: &Inner, now: u64) -> Vec<Value> {
        let fee = 1.0 + g.saved.settings.fee_bps as f64 / 10_000.0;
        let mut list: Vec<&RentalRecord> = g.rentals.iter().collect();
        list.sort_by_key(|r| (!r.ended && r.end_ms.is_none_or(|e| e > now), r.start_ms));
        list.reverse();
        let rigs = (self.rigs)();
        list.into_iter()
            .map(|r| {
                let ours = g
                    .saved
                    .state
                    .rentals
                    .iter()
                    .chain(g.saved.state.log.iter().filter_map(|e| match &e.outcome {
                        Outcome::Rented(x) => Some(x),
                        _ => None,
                    }))
                    .find(|x| x.mrr_id.as_deref() == Some(r.id.as_str()));
                let mut v = json!(r);
                v["ended"] = json!(r.ended || r.end_ms.is_some_and(|e| e <= now));
                v["cost_sats"] = json!(r
                    .paid_btc
                    .map(|p| ((p * 1e8 * fee * 1e6).round() / 1e6).ceil() as u64));
                if let Some(x) = ours {
                    v["worker"] = json!(x.worker);
                    v["purpose"] = json!(x.purpose);
                    if !v["ended"].as_bool().unwrap_or(true) {
                        v["link"] = json!(link(&rigs, &x.worker));
                    }
                }
                if let Some(by) = placed(g, r, ours.is_some()) {
                    v["placed"] = json!(by);
                }
                v
            })
            .collect()
    }

    /// Read the account's running and recent finished rentals from MRR.
    async fn read_rentals(&self, acct: &MrrAccount) {
        let read = async {
            let mut all = acct.rentals(false, 100).await?;
            let seen: HashSet<String> = all.iter().map(|r| r.id.clone()).collect();
            all.extend(
                acct.rentals(true, HISTORY)
                    .await?
                    .into_iter()
                    .filter(|r| !seen.contains(&r.id)),
            );
            Ok::<_, hashu_mint::oracle::mrr::MrrError>(all)
        };
        match read.await {
            Ok(all) => self.inner.lock().unwrap().rentals = all,
            Err(e) => {
                tracing::warn!(error = %e, "could not read the MRR rentals");
                self.failed(format!("MRR rentals: {e}"));
            }
        }
    }

    /// Read the listing, plan, then with Auto purchase on rent what was
    /// proposed. Does nothing without an MRR key.
    pub async fn pass(&self, inp: autorent::Inputs) {
        let Some(acct) = (self.account)() else {
            return;
        };
        let s = self.settings();
        // Saved pools and profiles of rentals the planner is about to forget.
        let now = now_ms();
        let old: Vec<(Option<String>, Option<String>)> = {
            let g = self.inner.lock().unwrap();
            g.saved
                .state
                .rentals
                .iter()
                .filter(|r| r.end_ms + 24 * 3_600_000 <= now)
                .map(|r| (r.pool_id.clone(), r.profile_id.clone()))
                .collect()
        };
        match self.read_listing(&s).await {
            Ok(listing) => {
                self.tick(now, &inp, &listing);
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not read the MRR listing");
                self.failed(format!("MRR listing: {e}"));
                return;
            }
        }
        self.read_rentals(&acct).await;
        for (pool, profile) in old {
            acct.forget(pool.as_deref(), profile.as_deref()).await;
        }
        if s.auto {
            self.auto_rent().await;
        }
    }

    /// The cheapest rigs overall, plus the cheapest of each doubling size up
    /// to [`SIZED_TO_THS`]: big rigs are cheapest, so they fill the pages
    /// read and smaller rigs would never show.
    async fn read_listing(
        &self,
        s: &Settings,
    ) -> Result<Vec<ListedRig>, hashu_mint::oracle::mrr::MrrError> {
        let max_min = s.lane_hours.max(s.finish_within_hours).floor() as u32;
        let mut out = self.client.fetch_listing(max_min, PAGES).await?;
        let mut seen: HashSet<u64> = out.iter().map(|r| r.id).collect();
        let mut hi = 1.0;
        while hi <= SIZED_TO_THS {
            let lo = if hi > 1.0 { hi / 2.0 } else { 0.0 };
            let more = self
                .client
                .fetch_listing_sized(max_min, Some((lo, hi)), 1)
                .await?;
            out.extend(more.into_iter().filter(|r| seen.insert(r.id)));
            hi *= 2.0;
        }
        Ok(out)
    }

    /// Rent every proposal, stopping (and pausing [`PAUSE_MS`]) at the first
    /// refusal.
    async fn auto_rent(&self) {
        let workers: Vec<String> = {
            let g = self.inner.lock().unwrap();
            if g.paused_until.is_some_and(|t| t > now_ms()) {
                return;
            }
            g.saved
                .state
                .proposals
                .iter()
                .filter_map(|e| match &e.outcome {
                    Outcome::Propose(r) => Some(r.worker.clone()),
                    _ => None,
                })
                .collect()
        };
        for w in workers {
            if let Err(e) = self.rent(&w, Placed::Auto).await {
                // A cap the spend has reached is not a refusal.
                if !e.contains("cap") {
                    self.inner.lock().unwrap().paused_until = Some(now_ms() + PAUSE_MS);
                    return;
                }
            }
        }
    }
}

/// Who placed rental `r`: as recorded, else made on MRR by hand if it is
/// not the mine's and started after recording began; `None` when unknown.
fn placed(g: &Inner, r: &RentalRecord, ours: bool) -> Option<Placed> {
    if let Some((_, by)) = g.saved.placed.iter().rev().find(|(id, _)| *id == r.id) {
        return Some(*by);
    }
    let since = g.saved.placed_since_ms?;
    (!ours && r.start_ms.is_some_and(|s| s >= since)).then_some(Placed::Manual)
}

/// Made at most two passes ago.
fn fresh_at(at_ms: u64, now: u64) -> bool {
    now.saturating_sub(at_ms) <= 2 * EVERY.as_millis() as u64
}

/// Plan every [`EVERY`], and within [`POLL`] of a redemption opening (a
/// fresh listing and backlog check then, not hours later). `inputs` reads
/// backlog, hashrate and price.
pub async fn run<F, Fut>(a: Arc<AutoRent>, inputs: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<autorent::Inputs>>,
{
    let mut tick = tokio::time::interval(POLL);
    let mut last: Option<tokio::time::Instant> = None;
    loop {
        tick.tick().await;
        if (a.account)().is_none() {
            continue;
        }
        let scheduled = last.is_none_or(|t| t.elapsed() >= EVERY);
        match inputs().await {
            Ok(inp) => {
                if scheduled || a.new_order(&inp) {
                    last = Some(tokio::time::Instant::now());
                    a.pass(inp).await;
                    a.plan_surface().await;
                }
            }
            Err(e) if scheduled => {
                last = Some(tokio::time::Instant::now());
                a.failed(format!("mine: {e}"));
            }
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_follows_the_router_s_rules_and_rig_windows() {
        let th = 1e12;
        let order = autorent::OpenOrder {
            size: 3600.0 * 10.0 * th,
            remaining: 3600.0 * 10.0 * th,
            routable: true,
            ..Default::default()
        };
        // A rig arriving after 30 min: done at 1.5 h.
        let rig = autorent::PlanRig {
            rate: 10.0 * th,
            on: None,
            from_s: 1800.0,
            until_s: f64::INFINITY,
        };
        let f = replay(std::slice::from_ref(&order), &[rig])[0].unwrap();
        assert!((f - 5400.0).abs() < 1.0, "{f}");
        let p = hashu_proxy::router::PlanInput {
            orders: vec![(
                hashu_proxy::eta::SimOrder {
                    size: 5.0,
                    remaining: 2.0,
                    rate_cap: Some(1.0),
                    waited: 3.0,
                    routable: true,
                },
                Some(7),
            )],
            rigs: vec![(
                hashu_proxy::eta::SimRig {
                    on: Some(0),
                    rate: 9.0,
                },
                Some("a.b".into()),
            )],
        };
        let (o, r) = plan_input(p);
        assert_eq!(
            o,
            vec![autorent::OpenOrder {
                size: 5.0,
                remaining: 2.0,
                rate_cap: Some(1.0),
                waited_s: 3.0,
                routable: true,
                opened_ms: Some(7),
            }]
        );
        assert_eq!(
            r,
            vec![autorent::LiveRig {
                rate: 9.0,
                on: Some(0),
                user: Some("a.b".into())
            }]
        );
    }
    use hashu_mint::autorent::Inputs;

    fn rig(id: u64, ths: f64, price: f64) -> ListedRig {
        ListedRig {
            id,
            ths,
            sats_per_th_day: price,
            min_hours: 3.0,
            max_hours: 24.0,
            rpi: Some(99.0),
        }
    }

    fn none() -> AccountFn {
        Arc::new(|| None)
    }

    fn at(base: String) -> AccountFn {
        Arc::new(move || {
            Some(MrrAccount::with_base(
                base.clone(),
                "sha256ab".into(),
                "K".into(),
                "S".into(),
            ))
        })
    }

    fn pool() -> Value {
        json!({ "pool": { "url": "stratum+tcp://mine.example:3335", "user": "hashu", "pass": "pw" } })
    }

    #[test]
    fn names_are_spells_and_unique() {
        let mut taken = HashSet::new();
        for _ in 0..200 {
            let n = worker_name(&taken);
            assert!(n.starts_with("mrr-"), "{n}");
            assert!(taken.insert(n));
        }
    }

    #[test]
    fn asks_first_by_default_and_proposes() {
        let a = AutoRent::load(
            None,
            MrrClient::new(),
            none(),
            Some("stratum+tcp://m:1".into()),
        )
        .unwrap();
        assert!(!a.settings().auto);
        let s = a.status(1);
        assert_eq!(s["settings"]["auto"], false);
        assert_eq!(s["settings"]["max_sats_per_day"], 15_000);
        assert_eq!(s["min_finish_within_hours"], json!(1.0 / 60.0));
        assert_eq!(s["pool"]["url"], "stratum+tcp://m:1");
        assert_eq!(s["pool"]["saved"], false);
        assert_eq!(s["has_key"], false);
        a.set(&json!({ "lanes": 1 })).unwrap();
        let e = a.tick(1, &Inputs::default(), &[rig(1, 32.0, 60.0)]);
        assert_eq!(e.len(), 1);
        let s = a.status(1);
        assert_eq!(s["proposals"][0]["outcome"], "propose");
        assert_eq!(s["running"], json!([]));
        assert_eq!(s["spent_24h_sats"], 0);
    }

    #[test]
    fn planned_price_needs_a_key_a_replay_and_a_fresh_pass() {
        let inp = Inputs {
            replay: Some(replay),
            ..Inputs::default()
        };
        let m = [rig(1, 100.0, 50.0)];
        let now = 1_000 * 3_600_000;
        let tih = 1_024.0 * 1_024.0;
        let a = AutoRent::load(
            None,
            MrrClient::new(),
            none(),
            Some("stratum+tcp://m:1".into()),
        )
        .unwrap();
        a.tick(now, &inp, &m);
        assert_eq!(a.planned_msat_per_pih(tih, now), None);
        assert!(a.status(now)["price_curve"].is_null());
        let a = AutoRent::load(
            None,
            MrrClient::new(),
            at("http://127.0.0.1:9".into()),
            Some("stratum+tcp://m:1".into()),
        )
        .unwrap();
        // No replay, no planned price.
        a.tick(now, &Inputs::default(), &m);
        assert_eq!(a.planned_msat_per_pih(tih, now), None);
        a.tick(now, &inp, &m);
        // No rigs of its own: 1,024 PiH rents the 100 TH/s rig, at its
        // price with MRR's 3% fee over the 99% it delivers.
        let p = a.planned_msat_per_pih(tih, now).unwrap();
        let want = autorent::msat_per_pih(50.0 * 1.03) / 0.99;
        assert!((p / want - 1.0).abs() < 0.01, "{p} vs {want}");
        let curve = &a.status(now)["price_curve"];
        assert_eq!(curve["points"].as_array().unwrap().len(), 16);
        // The ETA counts that rental only with Auto purchase on.
        assert_eq!(a.planned_finish_s(tih, now), None);
        let mut on = pool();
        on["auto"] = json!(true);
        a.set(&on).unwrap();
        a.tick(now, &inp, &m);
        let eta = a.planned_finish_s(tih, now).unwrap();
        assert!(eta > 0.0 && eta < 6.0 * 3_600.0, "{eta}");
        a.inner.lock().unwrap().paused_until = Some(now + 1);
        assert_eq!(a.planned_finish_s(tih, now), None);
        a.inner.lock().unwrap().paused_until = None;
        // Stale or failed: none.
        assert_eq!(
            a.planned_msat_per_pih(tih, now + 3 * EVERY.as_millis() as u64),
            None
        );
        a.failed("MRR listing: down".into());
        assert_eq!(a.planned_msat_per_pih(tih, now), None);
    }

    #[tokio::test]
    async fn price_surface_is_timed_from_the_listing_and_dropped_when_stale() {
        let inp = Inputs {
            replay: Some(replay),
            ..Inputs::default()
        };
        let m = [rig(1, 100.0, 50.0)];
        let now = 1_000 * 3_600_000;
        // No pass yet: nothing to plan from.
        let a = AutoRent::load(
            None,
            MrrClient::new(),
            at("http://127.0.0.1:9".into()),
            Some("stratum+tcp://m:1".into()),
        )
        .unwrap()
        .with_hashprice(Arc::new(|| Some(650.0)));
        a.plan_surface().await;
        assert!(a.status(now)["price_surface"].is_null());
        a.tick(now, &inp, &m);
        a.plan_surface().await;
        let p = &a.status(now + 1_000)["price_surface"];
        assert_eq!(p["at_ms"], json!(now));
        assert_eq!(p["hashprice_msat_per_pih"], json!(650.0));
        assert_eq!(p["cells"].as_array().unwrap().len(), 13);
        // Rentals count as mining at once: even 1 min rents.
        assert_eq!(p["cells"][0][0]["kind"], json!("rent"));
        assert_eq!(p["connect_s"], json!(0.0));
        // 256 PiH in 6 h: the 100 TH/s rig.
        let six = autorent::SURFACE_HOURS.iter().position(|h| *h == 6.0);
        assert_eq!(six, None);
        let eight = autorent::SURFACE_HOURS
            .iter()
            .position(|h| *h == 8.0)
            .unwrap();
        let r256 = autorent::SURFACE_SIZES_PIH
            .iter()
            .position(|x| *x == 256.0)
            .unwrap();
        assert_eq!(p["cells"][r256][eight]["kind"], json!("rent"));
        assert_eq!(p["hours"].as_array().unwrap().len(), 13);
        // The planned price is now the surface's row price, not the curve's.
        let rows = p["row_sats_per_pih"].as_array().unwrap();
        assert_eq!(rows.len(), 13);
        let tih = 256.0 * 1_024.0;
        let want = rows[r256].as_f64().unwrap() * 1_000.0;
        assert_eq!(a.planned_msat_per_pih(tih, now), Some(want));
        // Past the surface's sizes: the curve's.
        let big = 32_768.0 * 1_024.0;
        let curve = a.inner.lock().unwrap().curve.as_ref().unwrap().at(big);
        assert_eq!(a.planned_msat_per_pih(big, now), curve);
        // Two passes old, or the last pass failed: none.
        assert!(a.status(now + 3 * EVERY.as_millis() as u64)["price_surface"].is_null());
        a.failed("MRR listing: down".into());
        assert!(a.status(now)["price_surface"].is_null());
        // No key: none.
        let b = AutoRent::load(None, MrrClient::new(), none(), None).unwrap();
        b.tick(now, &inp, &m);
        b.plan_surface().await;
        assert!(b.status(now)["price_surface"].is_null());
    }

    /// The planned price on MRR's 2026-12-31 listing, with the own 7 TH/s
    /// and an empty queue, then a 2,000 PiH order waiting: prints the
    /// curve and how long it takes. `cargo test -p hashu --lib
    /// planned_price_on_a_real_listing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn planned_price_on_a_real_listing() {
        let raw = include_str!("../../hashu-proxy/tests/fixtures/mrr-sha256ab-2026-12-31.json");
        let m: Vec<ListedRig> = serde_json::from_str(raw).unwrap();
        let s = Settings::default();
        let own = |ths: f64| autorent::LiveRig {
            rate: ths * 1e12,
            on: None,
            user: Some("asherp.bitaxe".into()),
        };
        let pih = (1u64 << 50) as f64;
        for waiting in [0.0, 2_000.0] {
            let orders = if waiting > 0.0 {
                vec![autorent::OpenOrder {
                    size: waiting * pih,
                    remaining: waiting * pih,
                    routable: true,
                    opened_ms: Some(0),
                    ..Default::default()
                }]
            } else {
                vec![]
            };
            let inp = Inputs {
                orders,
                rigs: vec![own(5.5), own(1.5)],
                replay: Some(replay),
                ..Inputs::default()
            };
            let t = std::time::Instant::now();
            let c = autorent::price_curve(&s, &State::default(), 0, &inp, &m).unwrap();
            println!("waiting {waiting} PiH: {:?}", t.elapsed());
            for p in c.points {
                println!(
                    "{:>8} PiH  {:>8}  {} rigs {:.0} TH/s {} sats  done in {}",
                    p.tih / 1_024.0,
                    p.msat_per_pih.map_or("-".into(), |m| format!("{m:.0}")),
                    p.rigs,
                    p.ths,
                    p.cost_sats,
                    p.finish_s
                        .map_or("-".into(), |s| format!("{:.0} min", s / 60.0))
                );
            }
        }
    }

    /// The price surface on MRR's 2026-12-31 listing, own 7 TH/s, empty
    /// queue, hashprice 650 msat/PiH: prints it and how long it takes.
    /// `cargo test -p hashu --lib price_surface_on_a_real_listing --
    /// --ignored --nocapture`
    #[test]
    #[ignore]
    fn price_surface_on_a_real_listing() {
        let raw = include_str!("../../hashu-proxy/tests/fixtures/mrr-sha256ab-2026-12-31.json");
        let m: Vec<ListedRig> = serde_json::from_str(raw).unwrap();
        let own = |ths: f64| autorent::LiveRig {
            rate: ths * 1e12,
            on: None,
            user: Some("asherp.bitaxe".into()),
        };
        let inp = Inputs {
            rigs: vec![own(5.5), own(1.5)],
            replay: Some(replay),
            ..Inputs::default()
        };
        let t = std::time::Instant::now();
        let p = autorent::price_surface(
            &Settings::default(),
            &State::default(),
            0,
            &inp,
            &m,
            Some(650.0),
            None,
        )
        .unwrap();
        println!("{:?}", t.elapsed());
        for (pih, row) in p.sizes_pih.iter().zip(&p.cells) {
            let cells: Vec<String> = row
                .iter()
                .map(|c| match c.kind {
                    autorent::CellKind::Rent => format!(
                        "{:.0}/{:.0}",
                        c.sats_per_pih.unwrap(),
                        c.net_sats_per_pih.unwrap()
                    ),
                    k => format!("{k:?}"),
                })
                .collect();
            println!("{pih:>6} {}", cells.join("  "));
        }
    }

    #[test]
    fn the_budget_is_for_sale_only_with_a_key_and_auto_purchase_on() {
        let inp = Inputs {
            sale_msat_per_pih: Some(900.0),
            ..Inputs::default()
        };
        let m = [rig(1, 100.0, 50.0)];
        let now = 1_000 * 3_600_000;
        // No MRR key: nothing rents, nothing counts.
        let a = AutoRent::load(
            None,
            MrrClient::new(),
            none(),
            Some("stratum+tcp://m:1".into()),
        )
        .unwrap();
        let mut on = pool();
        on["auto"] = json!(true);
        a.set(&on).unwrap();
        a.tick(now, &inp, &m);
        assert!(a.status(now)["for_sale"]["tih"].as_f64().unwrap() > 0.0);
        assert_eq!(a.for_sale_tih(now), 0.0);
        // A key: counted with Auto purchase on, not off.
        let a = AutoRent::load(
            None,
            MrrClient::new(),
            at("http://127.0.0.1:9".into()),
            Some("stratum+tcp://m:1".into()),
        )
        .unwrap();
        a.tick(now, &inp, &m);
        assert_eq!(a.for_sale_tih(now), 0.0);
        let mut on = pool();
        on["auto"] = json!(true);
        a.set(&on).unwrap();
        a.tick(now, &inp, &m);
        let tih = a.for_sale_tih(now);
        assert!(tih > 0.0);
        assert_eq!(a.status(now)["for_sale_tih"].as_f64(), Some(tih));
        // It would bring the rig online at what it delivers.
        let ths = a.for_sale_ths(now);
        assert!((ths - 100.0 * m[0].delivery(&Settings::default())).abs() < 1e-9);
        // Two passes old: not counted.
        assert_eq!(a.for_sale_tih(now + 3 * EVERY.as_millis() as u64), 0.0);
        assert_eq!(a.for_sale_ths(now + 3 * EVERY.as_millis() as u64), 0.0);
        // A failed pass or a pause after a refusal stops it.
        a.failed("MRR listing: down".into());
        assert_eq!(a.for_sale_tih(now), 0.0);
        assert_eq!(a.for_sale_ths(now), 0.0);
        a.tick(now, &inp, &m);
        a.inner.lock().unwrap().paused_until = Some(now + 1);
        assert_eq!(a.for_sale_tih(now), 0.0);
        assert_eq!(a.for_sale_ths(now), 0.0);
    }

    #[test]
    fn set_validates_and_saves() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("autorent.json");
        let a = AutoRent::load(Some(p.clone()), MrrClient::new(), none(), None).unwrap();
        assert!(a
            .set(&json!({ "lanes": 11 }))
            .unwrap_err()
            .contains("lanes"));
        assert!(a
            .set(&json!({ "nope": 1 }))
            .unwrap_err()
            .contains("unknown"));
        assert!(a.set(&json!([1])).is_err());
        assert!(a.set(&json!({ "lanes": "x" })).is_err());
        assert!(a
            .set(&json!({ "auto": true }))
            .unwrap_err()
            .contains("pool"));
        assert!(a.set(&json!({ "pool": 1 })).is_err());
        for bad in [
            json!({ "url": "mine.example:3335", "user": "h" }),
            json!({ "url": "stratum+tcp://mine.example", "user": "h" }),
            json!({ "url": "stratum+tcp://mine.example:x", "user": "h" }),
            json!({ "url": "stratum+tcp://:3", "user": "h" }),
            json!({ "url": "stratum+tcp://m:3", "user": "a.b" }),
            json!({ "url": "stratum+tcp://m:3", "user": "" }),
        ] {
            assert!(a.set(&json!({ "pool": bad })).is_err(), "{bad}");
        }
        let s = a.set(&pool()).unwrap();
        assert_eq!(s["pool"]["pass_set"], true);
        assert!(!s.to_string().contains("\"pw\""), "password never shown");
        // No pass keeps the saved one.
        a.set(&json!({ "pool": { "user": "op" } })).unwrap();
        assert!(a
            .set(&json!({ "finish_within_hours": 0.01 }))
            .unwrap_err()
            .contains("at least 1 minute"));
        a.set(&json!({ "auto": true, "lanes": 2, "finish_within_hours": 3 }))
            .unwrap();
        let b = AutoRent::load(Some(p.clone()), MrrClient::new(), none(), None).unwrap();
        assert!(b.settings().auto);
        assert_eq!(b.settings().lanes, 2);
        assert_eq!(b.settings().finish_within_hours, 3.0);
        let s = b.status(1);
        assert_eq!(
            (s["pool"]["user"].as_str(), s["pool"]["pass_set"].as_bool()),
            (Some("op"), Some(true))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_redemption_opened_after_the_last_check_wakes_a_pass() {
        let a = AutoRent::load(None, MrrClient::new(), none(), None).unwrap();
        let order = |opened_ms| Inputs {
            orders: vec![autorent::OpenOrder {
                size: 1e18,
                remaining: 1e18,
                routable: true,
                opened_ms: Some(opened_ms),
                ..Default::default()
            }],
            ..Default::default()
        };
        // No check yet: the first pass runs on schedule anyway.
        assert!(!a.new_order(&order(1)));
        a.tick(1_000, &Inputs::default(), &[rig(1, 32.0, 60.0)]);
        assert!(!a.new_order(&order(900)));
        assert!(a.new_order(&order(2_000)));
        a.tick(3_000, &order(2_000), &[rig(1, 32.0, 60.0)]);
        assert!(!a.new_order(&order(2_000)));
    }

    #[test]
    fn saving_settings_plans_again_at_once() {
        let a = AutoRent::load(None, MrrClient::new(), none(), None).unwrap();
        let m: Vec<ListedRig> = (0..12)
            .map(|i| rig(i, 16.0 * 2f64.powi((i % 3) as i32), 60.0))
            .collect();
        // Every lane already started.
        a.inner.lock().unwrap().saved.state.origin_ms = Some(0);
        a.tick(100 * 3_600_000, &Inputs::default(), &m);
        let lanes = |v: &Value| {
            v["proposals"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["kind"] == "lane")
                .count()
        };
        assert_eq!(lanes(&a.status(0)), 0, "no base rigs by default");
        let v = a.set(&json!({ "lanes": 2 })).unwrap();
        assert_eq!(lanes(&v), 2, "{v}");
        assert_eq!(v["lane_ths"].as_array().unwrap().len(), 2);
        assert!(v["base_ths"].as_f64().unwrap() > 0.0);
        // A pool change alone keeps the proposals.
        let w = v["proposals"][0]["worker"].clone();
        let v = a.set(&pool()).unwrap();
        assert_eq!(v["proposals"][0]["worker"], w);
    }

    #[tokio::test]
    async fn listing_reads_every_size_band() {
        use axum::extract::Query;
        use std::collections::HashMap;
        let seen = Arc::new(Mutex::new(Vec::<HashMap<String, String>>::new()));
        let log = seen.clone();
        let app = axum::Router::new().route(
            "/rig",
            axum::routing::get(move |Query(q): Query<HashMap<String, String>>| {
                let log = log.clone();
                async move {
                    log.lock().unwrap().push(q);
                    axum::Json(json!({ "success": true, "data": { "records": [], "total": 0 } }))
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let a = AutoRent::load(
            None,
            MrrClient::with_base(base, "sha256ab".into()),
            none(),
            None,
        )
        .unwrap();
        a.read_listing(&a.settings()).await.unwrap();
        let q = seen.lock().unwrap();
        let bands: Vec<(&str, &str)> = q
            .iter()
            .filter_map(|q| Some((q.get("hash.min")?.as_str(), q.get("hash.max")?.as_str())))
            .collect();
        assert_eq!(q.len(), 13, "the overall page and 12 bands");
        assert_eq!(bands[0], ("0", "0.001"));
        assert_eq!(bands[5], ("0.016", "0.032"));
        assert_eq!(bands[11], ("1.024", "2.048"));
    }

    #[test]
    fn a_typed_password_the_mine_wont_count_is_refused() {
        let a = AutoRent::load(
            None,
            MrrClient::new(),
            none(),
            Some("stratum+tcp://mine.example:3335".into()),
        )
        .unwrap()
        .with_default_prefix(Arc::new(|| Some("hashu".into())))
        .with_rigs(Arc::new(|p: &str| p == "pw=op"), Arc::new(Vec::new));
        let e = a.set(&json!({ "pool": { "pass": "x" } })).unwrap_err();
        assert!(e.contains("won't count"), "{e}");
        assert_eq!(a.status(0)["pool"]["pass_auto"], true, "not saved");
        // The rig secret counts.
        let v = a.set(&json!({ "pool": { "pass": "pw=op" } })).unwrap();
        assert_eq!(v["pool"]["pass_auto"], false);
        // Empty goes back to the mine's own.
        let v = a.set(&json!({ "pool": { "pass": "" } })).unwrap();
        assert_eq!(v["pool"]["pass_auto"], true);
        assert!(a.status_with(0, true)["pool"]["pass"]
            .as_str()
            .unwrap()
            .starts_with("pw="));
        // Another pool takes any password.
        a.set(&json!({ "pool": { "url": "stratum+tcp://other.example:3333", "pass": "x" } }))
            .unwrap();
    }

    #[test]
    fn a_running_rental_says_how_it_reaches_the_mine() {
        let rigs = vec![
            ("hashu.mrr-accio-lumos".to_string(), true),
            ("hashu.mrr-nox-reparo".to_string(), false),
            ("asherp.bitaxe".to_string(), true),
        ];
        assert_eq!(link(&rigs, "mrr-accio-lumos"), "counted");
        assert_eq!(link(&rigs, "mrr-nox-reparo"), "uncounted");
        assert_eq!(link(&rigs, "mrr-lumos"), "offline");
    }

    #[test]
    fn pool_fills_in_from_the_mine_and_follows_it_until_edited() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("autorent.json");
        let prefix = Arc::new(Mutex::new(Some("asherp".to_string())));
        let load = |prefix: Arc<Mutex<Option<String>>>| {
            AutoRent::load(
                Some(p.clone()),
                MrrClient::new(),
                none(),
                Some("stratum+tcp://mine.example:3335".into()),
            )
            .unwrap()
            .with_default_prefix(Arc::new(move || prefix.lock().unwrap().clone()))
        };
        let a = load(prefix.clone());
        let v = a.status(0);
        assert_eq!(v["pool"]["url"], "stratum+tcp://mine.example:3335");
        assert_eq!(v["pool"]["user"], "asherp");
        assert_eq!(v["pool"]["ready"], true, "no Save pool needed");
        assert_eq!(v["pool"]["pass_auto"], true);
        assert!(v["pool"].get("pass").is_none(), "hidden unless revealed");
        let pass = a.status_with(0, true)["pool"]["pass"]
            .as_str()
            .unwrap()
            .to_string();
        let secret = pass.strip_prefix("pw=").unwrap();
        assert_eq!(secret.len(), 32);
        assert_eq!(
            a.rental_secret_sha256(),
            hashu_proxy::suppliers::secret_hash(secret)
        );
        // Kept across restarts.
        drop(a);
        let a = load(prefix.clone());
        assert_eq!(a.status_with(0, true)["pool"]["pass"], pass.as_str());
        // Auto purchase needs no saved pool.
        a.set(&json!({ "auto": true })).unwrap();
        // An unedited field follows the mine.
        *prefix.lock().unwrap() = Some("hashu".into());
        assert_eq!(a.status(0)["pool"]["user"], "hashu");
        // A saved field wins; saving it empty goes back to the mine's.
        let v = a.set(&json!({ "pool": { "user": "op" } })).unwrap();
        assert_eq!(
            (v["pool"]["user"].as_str(), v["pool"]["user_auto"].as_bool()),
            (Some("op"), Some(false))
        );
        let v = a.set(&json!({ "pool": { "user": "" } })).unwrap();
        assert_eq!(v["pool"]["user"], "hashu");
        // No prefix anywhere: the pool isn't ready and can't be saved
        // half-filled.
        *prefix.lock().unwrap() = None;
        assert_eq!(a.status(0)["pool"]["ready"], false);
        assert!(a
            .set(&json!({ "pool": { "url": "stratum+tcp://m:1" } }))
            .is_err());
    }

    #[test]
    fn unreadable_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("autorent.json");
        std::fs::write(&p, "{not json").unwrap();
        assert!(AutoRent::load(Some(p), MrrClient::new(), none(), None).is_err());
    }

    #[tokio::test]
    async fn no_key_no_listing_read_and_a_failed_read_shows() {
        let dead = MrrClient::with_base("http://127.0.0.1:9".into(), "sha256ab".into());
        let a = AutoRent::load(None, dead, none(), None).unwrap();
        a.pass(Inputs::default()).await;
        assert_eq!(a.status(0)["error"], Value::Null);
        let dead = MrrClient::with_base("http://127.0.0.1:9".into(), "sha256ab".into());
        let a = AutoRent::load(None, dead, at("http://127.0.0.1:9".into()), None).unwrap();
        a.pass(Inputs::default()).await;
        assert!(a.status(0)["error"]
            .as_str()
            .unwrap()
            .starts_with("MRR listing"));
    }

    fn record(id: &str, start_ms: u64) -> RentalRecord {
        RentalRecord {
            id: id.into(),
            rig_id: None,
            rig_name: "S19".into(),
            ths: 32.0,
            avg_ths: None,
            paid_btc: None,
            hours: 6.0,
            start_ms: Some(start_ms),
            end_ms: None,
            ended: false,
        }
    }

    #[test]
    fn placed_is_recorded_else_manual_on_mrr_else_unknown() {
        let mut g = Inner::default();
        g.saved.placed = vec![("1".into(), Placed::Auto), ("2".into(), Placed::Manual)];
        // Recording never began: only what was recorded.
        assert_eq!(placed(&g, &record("1", 5), true), Some(Placed::Auto));
        assert_eq!(placed(&g, &record("2", 5), true), Some(Placed::Manual));
        assert_eq!(placed(&g, &record("3", 5), false), None);
        g.saved.placed_since_ms = Some(100);
        // Made on MRR after recording began.
        assert_eq!(placed(&g, &record("3", 100), false), Some(Placed::Manual));
        // Before it, or the mine's own but unrecorded: unknown.
        assert_eq!(placed(&g, &record("3", 99), false), None);
        assert_eq!(placed(&g, &record("4", 200), true), None);
    }

    #[test]
    fn recording_starts_once_and_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("autorent.json");
        let a = AutoRent::load(Some(p.clone()), MrrClient::new(), none(), None).unwrap();
        let since = a.inner.lock().unwrap().saved.placed_since_ms.unwrap();
        let b = AutoRent::load(Some(p), MrrClient::new(), none(), None).unwrap();
        assert_eq!(b.inner.lock().unwrap().saved.placed_since_ms, Some(since));
    }

    /// A fake MRR: rents `ok_rig`, refuses every other rig.
    struct Fake {
        base: String,
        pools: Arc<Mutex<Vec<Value>>>,
    }

    impl Fake {
        fn pool_body(&self) -> Value {
            self.pools.lock().unwrap().last().cloned().unwrap()
        }
    }

    async fn fake_mrr(ok_rig: u64) -> Fake {
        use axum::routing::{delete, put};
        use axum::Json;
        let pools = Arc::new(Mutex::new(Vec::new()));
        let seen = pools.clone();
        let ok = |d: Value| Json(json!({ "success": true, "data": d }));
        let app = axum::Router::new()
            .route(
                "/account/pool",
                put(move |Json(b): Json<Value>| async move {
                    seen.lock().unwrap().push(b);
                    ok(json!({ "id": "11" }))
                }),
            )
            .route("/account/profile", put(move || async move { ok(json!({ "pid": "22" })) }))
            .route("/account/profile/{id}/{p}", put(move || async move { ok(json!({})) }))
            .route("/account/profile/{id}", delete(move || async move { ok(json!({})) }))
            .route("/account/pool/{id}", delete(move || async move { ok(json!({})) }))
            .route(
                "/rental",
                axum::routing::get(
                    move |axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                        let r = |id: &str, start: &str, end: &str| json!({
                            "id": id, "hashrate": { "advertised": { "hash": 32, "type": "th" } },
                            "price": { "paid": "0.00000500", "currency": "BTC" }, "length": "6",
                            "start": start, "end": end, "rig": { "id": "1", "name": "S19" } });
                        if q.get("history").map(String::as_str) == Some("true") {
                            ok(json!({ "rentals": [
                                r("400", "2026-12-29 01:00:00 UTC", "2026-12-29 07:00:00 UTC"),
                                r("555", "2099-01-01 00:00:00 UTC", "2099-01-01 06:00:00 UTC"),
                            ] }))
                        } else {
                            ok(json!({ "rentals": [r("555", "2099-01-01 00:00:00 UTC", "2099-01-01 06:00:00 UTC")] }))
                        }
                    },
                )
                .put(move |Json(b): Json<Value>| async move {
                    if b["rig"] == ok_rig {
                        ok(json!({ "id": "555", "price": { "paid": "0.00000500", "currency": "BTC" } }))
                    } else {
                        Json(json!({ "success": false, "data": { "message": "Rig is not available" } }))
                    }
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        Fake { base, pools }
    }

    #[tokio::test]
    async fn an_unsaved_pool_rents_with_the_mines_own_values() {
        let mrr = fake_mrr(1).await;
        let a = AutoRent::load(
            None,
            MrrClient::new(),
            at(mrr.base.clone()),
            Some("stratum+tcp://mine.example:3335".into()),
        )
        .unwrap()
        .with_default_prefix(Arc::new(|| Some("asherp".into())));
        a.set(&json!({ "lanes": 1 })).unwrap();
        a.tick(now_ms(), &Inputs::default(), &[rig(1, 32.0, 60.0)]);
        let w = a.status(0)["proposals"][0]["worker"]
            .as_str()
            .unwrap()
            .to_string();
        a.rent(&w, Placed::Manual).await.unwrap();
        let body = mrr.pool_body();
        assert_eq!(body["user"], format!("asherp.{w}"));
        assert_eq!(body["pass"], a.status_with(0, true)["pool"]["pass"]);
        assert!(body["pass"].as_str().unwrap().starts_with("pw="));
    }

    #[tokio::test]
    async fn rent_confirms_one_proposal_and_records_it() {
        let mrr = fake_mrr(1).await;
        let a = AutoRent::load(None, MrrClient::new(), at(mrr.base.clone()), None).unwrap();
        a.set(&json!({ "lanes": 1 })).unwrap();
        a.tick(now_ms(), &Inputs::default(), &[rig(1, 32.0, 60.0)]);
        let w = a.status(0)["proposals"][0]["worker"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            a.rent(&w, Placed::Manual)
                .await
                .unwrap_err()
                .contains("pool"),
            "needs a pool"
        );
        a.set(&pool()).unwrap();
        let s = a.rent(&w, Placed::Manual).await.unwrap();
        assert_eq!(s["proposals"], json!([]));
        assert_eq!(s["running"][0]["mrr_id"], "555");
        assert_eq!(s["running"][0]["worker"], w);
        // Paid 0.000005 BTC + 3%.
        assert_eq!(s["spent_24h_sats"], 515);
        assert_eq!(s["log"][0]["outcome"], "rented");
        // The list reads MRR again at once, not at the next pass.
        assert_eq!(s["rentals"][0]["id"], "555");
        assert_eq!(s["rentals"][0]["worker"], w);
        let body = mrr.pool_body();
        assert_eq!(body["user"], format!("hashu.{w}"));
        assert_eq!(body["host"], "mine.example");
        assert_eq!(body["port"], 3335);
        assert_eq!(body["pass"], "pw");
        // Gone: no second rent.
        assert!(a.rent(&w, Placed::Manual).await.is_err());
        // Running and finished rentals from MRR; the mine's own is named.
        let acct = (a.account)().unwrap();
        a.read_rentals(&acct).await;
        let s = a.status(now_ms());
        let r = s["rentals"].as_array().unwrap();
        assert_eq!(r.len(), 2, "{r:?}");
        assert_eq!(
            (r[0]["id"].as_str(), r[0]["ended"].as_bool()),
            (Some("555"), Some(false))
        );
        assert_eq!(r[0]["worker"], w);
        assert_eq!(r[0]["purpose"]["kind"], "lane");
        assert_eq!(r[0]["placed"], "manual");
        assert_eq!(r[0]["link"], "offline", "no rig connected");
        assert!(r[1].get("link").is_none(), "ended");
        assert_eq!(
            (r[1]["id"].as_str(), r[1]["ended"].as_bool()),
            (Some("400"), Some(true))
        );
        assert_eq!(r[1]["cost_sats"], 515);
        assert!(r[1].get("worker").is_none());
        // Not the mine's, but from before it recorded who placed rentals.
        assert!(r[1].get("placed").is_none());
        // A failed read shows.
        let dead = MrrAccount::with_base(
            "http://127.0.0.1:9".into(),
            "sha256ab".into(),
            "K".into(),
            "S".into(),
        );
        a.read_rentals(&dead).await;
        assert!(a.status(0)["error"]
            .as_str()
            .unwrap()
            .starts_with("MRR rentals"));
    }

    #[tokio::test]
    async fn auto_purchase_rents_and_pauses_after_a_refusal() {
        let mrr = fake_mrr(1).await;
        let a = AutoRent::load(None, MrrClient::new(), at(mrr.base.clone()), None).unwrap();
        a.set(&pool()).unwrap();
        a.set(&json!({ "auto": true, "lanes": 2, "lane_hours": 6.0 }))
            .unwrap();
        // Lane 0 only at the start: rig 1 is cheapest and is rented.
        a.tick(
            now_ms(),
            &Inputs::default(),
            &[rig(1, 32.0, 60.0), rig(2, 32.0, 70.0)],
        );
        a.auto_rent().await;
        let s = a.status(now_ms());
        assert_eq!(s["running"].as_array().unwrap().len(), 1);
        assert_eq!(s["paused_until_ms"], Value::Null);
        assert_eq!(
            a.inner.lock().unwrap().saved.placed,
            vec![("555".to_string(), Placed::Auto)]
        );
        // A refused rig pauses auto purchase.
        let mut st = a.inner.lock().unwrap().saved.state.clone();
        st.proposals.clear();
        let mut r = st.rentals[0].clone();
        r.rig_id = 2;
        r.worker = "mrr-x".into();
        r.mrr_id = None;
        st.proposals.push(Entry {
            at_ms: 0,
            outcome: Outcome::Propose(r),
        });
        a.inner.lock().unwrap().saved.state = st;
        a.auto_rent().await;
        let s = a.status(now_ms());
        assert!(s["paused_until_ms"].as_u64().is_some());
        assert_eq!(s["log"][0]["outcome"], "failed");
    }
}
