//! Mint operator GUI and its API, served on the control port (issue #3).
//!
//! `hashu mint run` serves this on `--control-bind` (127.0.0.1:3334 by
//! default) instead of the bare proxy control server. Everything the proxy
//! control API served still answers the same way (`GET /status`,
//! `POST /redemptions`), so the MDK app keeps working. Added:
//!
//! - `GET /`: the operator page (`operator.html`, no external assets).
//! - `GET /api/operator`: mint state, price, obligations, redemptions with
//!   progress, proxy counters and the current hashrate.
//! - `GET /api/hashrate?since=<unix ms>`: the hashrate series, and when
//!   each rig was connected (`sessions`, recorded since `sessions_since_ms`).
//! - `GET /api/hashrate/history?from=<unix ms>&step=<s>`: the same over a
//!   longer span (up to 30 days, from the ops database), one sample per step.
//! - `GET /api/track?id=<redemption id>`: one redemption's delivered work
//!   over time (the current redemption without `id`).
//! - `POST /api/controls`: `{ "issuance_paused": bool, "markup_bps": int,
//!   "heat_j_per_th": number, "price_source": "market" | "rental" | "planned" | "fixed",
//!   "fixed_msat_per_pih": number }`, every field optional. Pausing makes
//!   every rail refuse new mint quotes; redemptions and the proxy keep
//!   running. `price_source: "fixed"` sells at `fixed_msat_per_pih` as is
//!   (no markup); `"market"` follows MRR/Esplora plus the markup, with the
//!   fixed price covering while the source is stale; `"rental"` follows
//!   what the running MRR rentals cost (price paid plus MRR's fee, averaged
//!   by TH/s) plus the markup, falling back to the market, then the fixed
//!   price, while no rental cost is known; `"planned"` prices each purchase
//!   at what the rental planner would pay (fee included) for the rigs it
//!   would rent if that purchase were redeemed at once, plus the markup,
//!   as `"rental"` where it would rent nothing. Quotes already issued
//!   keep their price.
//!   `heat_j_per_th` is the J/TH assumed for rigs not named after a model.
//!   `epoch_end_pause_hours` (with epochs on; default 24, 0 to 336): the
//!   current epoch stops selling that long before it ends, so every buyer
//!   has at least that long to redeem; later epochs keep selling.
//! - `POST /api/test-mint` `{ "amount_tih": n }`: mint test TiH without a
//!   payment and return the token, to rehearse a redemption on a live mint.
//!   It counts as issued ecash (an obligation) like any other TiH.
//! - `POST /api/test-redeem` `{ token, pool_url, worker_name }`: redeem it.
//! - `POST /api/inbox/send-hashes` `{ "peer", "amount_tih", "note"?,
//!   "epoch"? }`: mint
//!   hashes the same way and send them to `peer` (npub or hex) in a NIP-17
//!   direct message from the mint whose content is a NUT-18 payment payload
//!   `{mint, unit, memo, proofs}`, the note as its memo. Cashu wallets that
//!   take NUT-18 payments over Nostr (Cashu.me, hashu.me) receive it as an
//!   incoming payment. If the message cannot be sent the hashes come back
//!   as a `cashuB` token in the error so they are not lost. With epochs on,
//!   `epoch` dates them to a future epoch within the horizon (#126): checked
//!   against that epoch's capacity, owed in it rather than now, and signed
//!   with its keyset, so wallets can spend them only once it starts (Hashu's
//!   wallet can pass them on before). Left out, or the current epoch, sells
//!   as before.
//! - `GET /api/capacity`: rented hashrate, TiH it can still deliver, TiH
//!   owed and TiH available to sell (see `hashu_mint::capacity`).
//! - `GET /api/operator` also carries `heat`: the heat the hashrate turned
//!   into, estimated as work × J/TH (see `hashu_mint::heat`).
//! - `GET /api/operator` also carries `backups`: the last off-droplet
//!   backup and a warning if it failed or is late (see [`crate::backups`]).
//! - `POST /api/backup-now`: ask the backup job to back up now.
//! - `GET /api/mrr`: whether MRR rental sync is connected, from env or the
//!   GUI, the key's last 4 characters and the rental filter (never the
//!   secret). `POST /api/mrr/name-workers` gives rentals sharing a worker
//!   on this mine spell names of their own. `POST /api/mrr`: `{ "key", "secret", "rental_ids"? }`
//!   connects after one test call to MRR, `{ "rental_ids" }` changes the
//!   filter, `{ "disconnect": true }` stops. Saved to `mrr.json` (0600) and
//!   preferred over `MRR_API_KEY` on restart (see `crate::mrr_sync`).
//! - `GET /api/nicehash`: whether a NiceHash API key is set, from env or
//!   the GUI, the key's last 4 characters, the organization id and the
//!   last balance check (never the secret). `POST /api/nicehash`:
//!   `{ "key", "secret", "org_id" }` saves them after NiceHash accepts
//!   them (a balance read), `{ "check": true }` reads the balance again,
//!   `{ "clear": true }` forgets them. Saved to `nicehash.json` (0600) and
//!   preferred over `NICEHASH_API_KEY` on restart.
//! - `POST /api/capacity`: `{ "rentals": [{ "ths", "hours" | "end_ms",
//!   "label"?, "id"? }], "limit": bool | null, "live_horizon_hours":
//!   hours | null }`, every field optional. `rentals` replaces the
//!   operator's time-limited hashrate (the GUI's list on the capacity card;
//!   MRR rentals sync on their own): its TH/s come out of the live average
//!   at once and it sells only until it ends; `limit: null` goes back to
//!   automatic.
//!   `live_horizon_hours` sells a stock backed by the connected rigs
//!   (above what rentals declare): topped up every hour to their
//!   EWMA hashrate (half-life horizon / 2) × the horizon, drawn down by
//!   sales in between (#92); `null` turns it off. `"restock_live": true`
//!   restocks now instead of waiting for the hour.
//!
//! - `GET /api/sat-mints`: the sat mints whose ecash the mine takes as
//!   payment for redemption requests (see [`crate::sat_mints`]), each with
//!   the sats the mine holds there. `POST /api/sat-mints` `{ "add": url }`
//!   checks the mint (it must answer and melt sats over Lightning) and
//!   trusts it; `{ "remove": url }` stops. Saved with the settings below.
//! - `GET /api/ehash-mints`: the ehash pools (Hashpool-style mints) whose
//!   ehash the mine swaps for TiH (see [`crate::ehash_swap`]), each with
//!   the ehash held there per pool unit and `sweep_key`, the public key
//!   Hashpool redemptions are mined to there (see [`crate::sweep`]).
//!   `POST /api/ehash-mints`
//!   `{ "add": url }` checks the pool (it must publish
//!   `/v1/ehash/epochs`) and trusts it; `{ "remove": url }` stops. Saved
//!   with the settings below.
//!
//! - `GET /api/rig-efficiency`: the J/TH the operator states per worker,
//!   the rigs seen lately with their measured hashrate, and the mine's
//!   current efficiency. `POST /api/rig-efficiency`
//!   `{ "set": { "<worker>": J/TH | null } }` states or clears them (see
//!   [`hashu_proxy::efficiency`]); a rig with none has no efficiency and
//!   the mine assumes nothing for it. Saved with the settings below.
//!   Each row's `rig_j_per_th` is what the rig states for itself with
//!   `jth=` in its password, or `w=` (`rig_watts`) over its measured rate
//!   (not saved); `j_per_th` wins over it.
//!
//! - `GET /api/miner-deliveries`: hashes each miner (supplier key)
//!   delivered to redemptions, in total and per redemption (see
//!   [`hashu_proxy::deliveries`]). Kept across restarts.
//!
//! - `GET /api/offers`: shared mine miners' offers, cheapest first, each
//!   with the miner's average hashrate and what it can sell now (see
//!   [`crate::shared_mine`]).
//!
//! - `GET /api/expired-pool`: the designated pool for expired epochs (see
//!   [`crate::expired`]): whether it is on, the pool, where the setting
//!   comes from (`settings` or `env`), the epochs sealed so far and the
//!   first epoch it seals. `POST /api/expired-pool`
//!   `{ "on": true, "mint": url, "stratum": url, "worker"?: name,
//!   "backups"?: [{ "mint", "stratum" }] }` checks each pool's mint (it
//!   must publish `/v1/ehash/epochs`) and turns it on (backups: up to 3
//!   more ehash pools the mine's redemption fails over to, in order):
//!   every epoch that ends from then on, starting with the current one, is
//!   sealed and mined into the pool. `{ "on": false }` stops sealing new
//!   epochs (the pool is kept, for epochs already sealed and for turning it
//!   back on). Saved with the settings below; the saved choice wins over
//!   `HASHU_EXPIRED_POOL_*`. Its `stalled` (`{ since_ms, why }`, `why`
//!   `mint` or `work`) is the alert that mining sealed epochs has made no
//!   progress for an hour: the operator needs another ehash pool.
//!   `POST /api/expired-pool/release` `{ "epoch": n }` opens claims on
//!   sealed epoch `n` early: holders claim the ehash it already earned at
//!   full value, and the rest keeps being mined for it. Nothing converts
//!   1:1. Refused once the epoch is mined and claimable, or while it holds
//!   no ehash.
//!
//! - `GET /api/reserve`: the ehash reserve (see [`crate::reserve`]): the
//!   rule `owed <= planned supply + reserve` counted afresh (owed, the
//!   operator's planned supply as a forecast, the reserve's ehash per
//!   pool day, the gap) and whether sales are held for it.
//!   `POST /api/reserve` `{ "on"?: bool, "public"?: bool }`: `on` turns it
//!   on (it needs the pool for expired epochs on: the reserve is mined
//!   there) or off; `public` publishes the view at `GET /v1/hashu/reserve`
//!   (off by default: 404 there). Saved with the settings below.
//!
//! - `GET /api/terms`: the seller and terms values (seller name, entity,
//!   governing law, arbitration rules and venue, contact), each from the
//!   environment unless the operator saved one. `POST /api/terms`
//!   `{ "set": { "CONTACT": "…" | null } }` saves or clears them.
//!
//! - `GET /api/rig-sessions`: how long ended rig sessions (with the IP
//!   address each rig connected from) are kept, 90 days by default.
//!   `POST /api/rig-sessions` `{ "keep_days": n }` sets it (1 to 3650).
//!
//! `POST /api/controls` settings are saved to `operator-settings.json` in the
//! data dir and capacity to `capacity.json`, so both survive a restart; a
//! saved value wins over its command-line flag.
//!
//! The controls change what the mint sells, so like `POST /redemptions` they
//! trust whoever can reach the port: keep `--control-bind` on loopback.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use cdk::mint::Mint;
use hashu_core::denom::{
    msat_per_pih_from_sats_per_ths, sats_per_th_day, TIH_PER_EIH, TIH_PER_PIH,
};
use hashu_core::hashprice::{HashpriceOracle, HashpriceSample};
use hashu_core::redemption::{RedemptionLedger, HASHES_PER_TIH};
use hashu_mint::capacity::{rental_from_json, CapacityBook};
use hashu_mint::epoch::Epochs;
use hashu_mint::heat;
use hashu_mint::payment::tih_unit;
use hashu_mint::pricing::{Priced, PricingError, TihPricer};
use hashu_proxy::control::{route as control_route, ControlState};
use hashu_proxy::deliveries::MinerDeliveries;
use hashu_proxy::efficiency::RigEfficiency;
use hashu_proxy::meter::HashrateMeter;
use serde_json::{json, Value};

use crate::checkout::{self, CheckoutState};
use hashu_proxy::reliability::OPERATOR_MINT;

const PAGE: &str = include_str!("operator.html");
/// The page with the checkout's amount picker and the icon inlined.
static PAGE_HTML: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| with_icon(&crate::checkout::with_amount_js(PAGE)));

/// The operator app's icon (hashu.me `public-operator/icons`), so the
/// dashboard's tab and home screen shortcut look like the app.
const ICON_32: &[u8] = include_bytes!("assets/operator-icon-32.png");
const ICON_180: &[u8] = include_bytes!("assets/operator-icon-180.png");
const ICON_SLOT: &str = "<!--HASHU_ICON-->";

/// `<link>` tags for the operator icon as data URLs: the login page shows
/// it too, and it needs no route past the login.
static ICON_LINKS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    use base64::Engine;
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    format!(
        "<link rel=\"icon\" type=\"image/png\" sizes=\"32x32\" href=\"data:image/png;base64,{}\">\n\
         <link rel=\"apple-touch-icon\" sizes=\"180x180\" href=\"data:image/png;base64,{}\">",
        b64(ICON_32),
        b64(ICON_180)
    )
});

/// `page` with the operator icon in its `<!--HASHU_ICON-->` slot.
pub(crate) fn with_icon(page: &str) -> String {
    debug_assert!(page.contains(ICON_SLOT), "page has no icon slot");
    page.replacen(ICON_SLOT, &ICON_LINKS, 1)
}

/// Lowest markup the GUI accepts: −90%, so a price can never reach zero.
pub const MIN_MARKUP_BPS: i64 = -9_000;
/// Highest markup the GUI accepts: +1000%.
pub const MAX_MARKUP_BPS: i64 = 100_000;
/// Range of miner efficiencies the heat estimate accepts, J/TH.
/// Default hours before an epoch ends when its own vouchers stop selling:
/// every buyer gets at least a day to redeem.
pub const DEFAULT_EPOCH_END_PAUSE_HOURS: f64 = 24.0;
pub const HEAT_J_PER_TH_RANGE: std::ops::RangeInclusive<f64> = 1.0..=500.0;
/// Fixed prices the GUI accepts, msat per PiH (≈ 600 today).
pub const FIXED_MSAT_PER_PIH_RANGE: std::ops::RangeInclusive<f64> = 1.0..=1e12;

/// Where the Lightning price comes from (`price_source` in the API).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceMode {
    /// The live market source (MRR or Esplora) plus the markup; the fixed
    /// price, if set, covers for the source while it has no fresh price.
    Market,
    /// The operator's fixed msat per PiH, as is: no markup.
    Fixed,
    /// What the running rentals cost (MRR's price paid plus its fee,
    /// averaged by TH/s) plus the markup. With no rental cost known it
    /// falls back to the market, then the fixed price.
    Rental,
    /// What the rental planner would pay, MRR's fee included, for the rigs
    /// it would rent if the purchase were redeemed at once, plus the
    /// markup: priced by purchase size. When it would rent nothing (the
    /// rigs there finish it in time) or has no fresh plan, as [`Self::Rental`].
    Planned,
}

impl PriceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PriceMode::Market => "market",
            PriceMode::Fixed => "fixed",
            PriceMode::Rental => "rental",
            PriceMode::Planned => "planned",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "market" => Some(PriceMode::Market),
            "fixed" => Some(PriceMode::Fixed),
            "rental" => Some(PriceMode::Rental),
            "planned" => Some(PriceMode::Planned),
            _ => None,
        }
    }
}

/// A live hashprice source the market mode follows.
pub struct MarketSource {
    /// `mrr` or `esplora`.
    pub name: &'static str,
    pub oracle: Arc<dyn HashpriceOracle + Send + Sync>,
}

impl fmt::Debug for MarketSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MarketSource")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// The rental planner's price for a purchase of so many TiH, msat per PiH
/// before markup (see [`PriceMode::Planned`]).
pub type PlannedPriceFn = Arc<dyn Fn(f64) -> Option<f64> + Send + Sync>;

/// [`PlannedPriceFn`], set once at start-up.
#[derive(Default)]
pub struct PlannedPrice(std::sync::OnceLock<PlannedPriceFn>);

impl fmt::Debug for PlannedPrice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.get().is_some() {
            "PlannedPrice(set)"
        } else {
            "PlannedPrice(unset)"
        })
    }
}

/// Live mint settings the operator can change while the daemon runs.
#[derive(Debug)]
pub struct MintControls {
    issuance_paused: AtomicBool,
    markup_bps: AtomicI64,
    /// Where the price comes from: [`PriceMode`] as a u8.
    price_mode: AtomicU8,
    /// Fixed price in msat per PiH, as f64 bits; 0 means none set.
    fixed_msat_per_pih: AtomicU64,
    /// The live price source, if the mint has one (`--price mrr|esplora`).
    market: std::sync::OnceLock<MarketSource>,
    /// Default J/TH for the heat estimate, as f64 bits.
    heat_j_per_th: AtomicU64,
    /// Rented hashrate and what is owed against it: caps issuance.
    pub capacity: Arc<CapacityBook>,
    /// Sat mints whose ecash the mine takes as payment (see
    /// [`crate::sat_mints`]), as normalized mint URLs. Empty: none.
    trusted_sat_mints: Mutex<Vec<String>>,
    /// Ehash pools (Hashpool-style mints) whose ehash the mine swaps for
    /// TiH (see [`crate::ehash_swap`]), as normalized mint URLs. Empty:
    /// none.
    trusted_ehash_mints: Mutex<Vec<String>>,
    /// Ehash pools the operator switched off: listed (with the ehash the
    /// mine holds there) but their ehash isn't swapped.
    ehash_mints_off: Mutex<Vec<String>>,
    /// Hold sat payments from trusted mints and melt each mint's batch to
    /// the mine's node once it holds this many sats (see
    /// [`crate::sat_mints`]). Unset: every payment melts at once.
    sat_melt_at_sats: Mutex<Option<u64>>,
    /// J/TH the operator states per worker (see
    /// [`hashu_proxy::efficiency`]): what the mine reports as its
    /// efficiency. A rig not listed has none, and nothing is assumed.
    pub rig_efficiency: Arc<RigEfficiency>,
    /// Hashes each miner delivered to each redemption (see
    /// [`hashu_proxy::deliveries`]): what a shared mine pays miners by.
    pub miner_deliveries: Arc<MinerDeliveries>,
    /// Shared mine miners' offers in the ops database (see
    /// [`crate::shared_mine`]); unset without one.
    pub offers: std::sync::OnceLock<Arc<crate::shared_mine::OfferStore>>,
    /// The rental planner's price by purchase size; unset without one.
    planned: PlannedPrice,
    /// The backup job's runs in the ops database (see
    /// [`crate::backups`]); unset without one.
    pub backups: std::sync::OnceLock<Arc<crate::backups::BackupLog>>,
    /// The designated pool for expired epochs as the operator set it (see
    /// [`crate::expired`]). Unset: the environment's, if any.
    expired_pool: Mutex<Option<ExpiredPoolSetting>>,
    /// The designated pool from the environment
    /// (`HASHU_EXPIRED_POOL_*`): where the mine starts until the operator
    /// sets one.
    expired_pool_env: Mutex<Option<ExpiredPoolSetting>>,
    /// The default pool and account as the operator set them. Unset: the
    /// environment's (`HASHU_UPSTREAM`, `HASHU_UPSTREAM_ACCOUNT`).
    default_pool: Mutex<Option<DefaultPoolSetting>>,
    /// The default pool from the environment, the starting value.
    default_pool_env: Mutex<Option<DefaultPoolSetting>>,
    /// SHA-256 of the rig secret the operator set (never the secret).
    /// Unset: the environment's (`HASHU_OPERATOR_SECRET_SHA256`).
    rig_secret_sha256: Mutex<Option<String>>,
    /// The environment's rig secret hash, the starting value.
    rig_secret_env: Mutex<Option<String>>,
    /// The ehash reserve (#257, see [`crate::reserve`]): a gap in what the
    /// mine owes holds sales and is mined into the reserve. Off by default.
    ehash_reserve: AtomicBool,
    /// The reserve's view is public at `GET /v1/hashu/reserve`. Off by
    /// default.
    reserve_public: AtomicBool,
    /// The seller and terms values (see [`crate::terms::Terms`]): the
    /// environment's, with the operator's saved ones over them.
    pub terms: Arc<crate::terms::Terms>,
    /// Hours before an epoch ends when its own vouchers stop selling, as
    /// f64 bits (see [`Epochs::set_close_hours`]). With epochs on.
    epoch_end_pause_hours: AtomicU64,
    /// The operator mint's epochs, when on: where the pause applies.
    epochs: std::sync::OnceLock<Arc<Epochs>>,
    /// Where the settings above are saved (see [`MintControls::persist_to`]).
    /// The lock also serialises writes of the file.
    settings_path: Mutex<Option<PathBuf>>,
}

/// Most sat mints an operator can trust at once.
pub const MAX_TRUSTED_SAT_MINTS: usize = 20;

/// Highest batch melt threshold: 1 BTC. Held ecash is that mint's IOU, so
/// a mine shouldn't sit on more.
pub const MAX_SAT_MELT_AT_SATS: u64 = 100_000_000;

/// Most ehash pools an operator can trust at once.
pub const MAX_TRUSTED_EHASH_MINTS: usize = 20;

/// The designated pool for expired epochs, as saved: the pool and whether
/// ended epochs are sealed into it. Off keeps the pool, for epochs sealed
/// before and for turning it back on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExpiredPoolSetting {
    pub on: bool,
    /// The pool's mint (http(s)).
    pub mint: String,
    /// The pool's stratum endpoint.
    pub stratum: String,
    /// Worker after the mine's key in the pool's username.
    #[serde(default)]
    pub worker: String,
    /// Backup ehash pools, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backups: Vec<ExpiredPoolBackup>,
}

/// The operator's default pool, as saved: where idle rigs mine and the
/// pool account Hashu's own rigs authorize under there (`<account>.<rig>`,
/// see [`hashu_proxy::router::default_worker`]). Changing it never needs
/// the rigs touched.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DefaultPoolSetting {
    /// The pool as typed (`stratum+tcp://`, `stratum+ssl://`,
    /// `stratum2+tcp://`).
    pub url: String,
    /// Pool account; `None` passes each rig's own user through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

impl DefaultPoolSetting {
    /// Check the setting into what the router runs.
    pub fn check(&self) -> Result<hashu_proxy::router::DefaultPool, String> {
        let url = self.url.trim();
        let upstream = hashu_proxy::upstream::normalize_upstream(url).ok_or_else(|| {
            format!(
                "pool must be stratum+tcp://host:port, stratum+ssl://host:port or stratum2+tcp://host[:port]/<authority key> (got {url})"
            )
        })?;
        let account = hashu_proxy::router::check_default_account(self.account.as_deref())?;
        Ok(hashu_proxy::router::DefaultPool { upstream, account })
    }
}

/// A backup ehash pool for expired epochs, as saved.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExpiredPoolBackup {
    pub mint: String,
    pub stratum: String,
}

impl ExpiredPoolSetting {
    /// Check the setting into the pool it names.
    pub fn check(&self) -> Result<crate::expired::Config, String> {
        let main = crate::expired::check(&self.mint, &self.stratum, &self.worker)?;
        let backups: Vec<(String, String)> = self
            .backups
            .iter()
            .map(|b| (b.mint.clone(), b.stratum.clone()))
            .collect();
        crate::expired::check_backups(&main, &backups)
    }

    /// The setting for pool `c`, on or off.
    pub fn from_config(c: crate::expired::Config, on: bool) -> Self {
        Self {
            on,
            mint: c.mint_url,
            stratum: c.stratum_url,
            worker: c.worker,
            backups: c
                .backups
                .into_iter()
                .map(|b| ExpiredPoolBackup {
                    mint: b.mint_url,
                    stratum: b.stratum_url,
                })
                .collect(),
        }
    }
}

/// The operator settings saved to `operator-settings.json` in the data dir,
/// so a restart keeps what the operator set in the GUI. Capacity (rentals,
/// limit) is saved separately in `capacity.json` by [`CapacityBook`].
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct SavedSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issuance_paused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    markup_bps: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    heat_j_per_th: Option<f64>,
    /// `market` or `fixed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    price_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixed_msat_per_pih: Option<f64>,
    /// Sat mints whose ecash the mine takes as payment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trusted_sat_mints: Option<Vec<String>>,
    /// Ehash pools whose ehash the mine swaps for TiH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trusted_ehash_mints: Option<Vec<String>>,
    /// Ehash pools switched off (listed, not swapped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ehash_mints_off: Option<Vec<String>>,
    /// Held sats per trusted mint that start a batch melt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sat_melt_at_sats: Option<u64>,
    /// Operator-stated J/TH per worker name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rig_j_per_th: Option<BTreeMap<String, f64>>,
    /// Designated pool for expired epochs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expired_pool: Option<ExpiredPoolSetting>,
    /// Default pool and account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    default_pool: Option<DefaultPoolSetting>,
    /// SHA-256 of the operator's rig secret (never the secret itself).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rig_secret_sha256: Option<String>,
    /// The ehash reserve is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ehash_reserve: Option<bool>,
    /// The reserve's view is public.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reserve_public: Option<bool>,
    /// Days ended rig sessions (with IP addresses) are kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rig_session_keep_days: Option<u64>,
    /// Seller and terms values the operator set, by placeholder name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    terms: BTreeMap<String, String>,
    /// Hours before an epoch ends when its vouchers stop selling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    epoch_end_pause_hours: Option<f64>,
}

impl MintControls {
    pub fn new(markup_bps: i64) -> Self {
        Self::with_capacity(markup_bps, Arc::new(CapacityBook::new()))
    }
    pub fn with_capacity(markup_bps: i64, capacity: Arc<CapacityBook>) -> Self {
        Self {
            issuance_paused: AtomicBool::new(false),
            markup_bps: AtomicI64::new(markup_bps.clamp(MIN_MARKUP_BPS, MAX_MARKUP_BPS)),
            price_mode: AtomicU8::new(PriceMode::Market as u8),
            fixed_msat_per_pih: AtomicU64::new(0),
            market: std::sync::OnceLock::new(),
            heat_j_per_th: AtomicU64::new(heat::DEFAULT_J_PER_TH.to_bits()),
            capacity,
            trusted_sat_mints: Mutex::new(Vec::new()),
            trusted_ehash_mints: Mutex::new(Vec::new()),
            ehash_mints_off: Mutex::new(Vec::new()),
            sat_melt_at_sats: Mutex::new(None),
            rig_efficiency: Arc::new(RigEfficiency::new()),
            miner_deliveries: Arc::new(MinerDeliveries::new()),
            offers: std::sync::OnceLock::new(),
            planned: PlannedPrice::default(),
            backups: std::sync::OnceLock::new(),
            expired_pool: Mutex::new(None),
            expired_pool_env: Mutex::new(None),
            default_pool: Mutex::new(None),
            default_pool_env: Mutex::new(None),
            rig_secret_sha256: Mutex::new(None),
            rig_secret_env: Mutex::new(None),
            ehash_reserve: AtomicBool::new(false),
            reserve_public: AtomicBool::new(false),
            terms: Arc::new(crate::terms::Terms::default()),
            epoch_end_pause_hours: AtomicU64::new(DEFAULT_EPOCH_END_PAUSE_HOURS.to_bits()),
            epochs: std::sync::OnceLock::new(),
            settings_path: Mutex::new(None),
        }
    }

    /// Load the settings saved at `path`, if any, over the current ones (the
    /// command-line defaults), and save every later change there. A saved
    /// value wins over its flag: it is what the operator last chose.
    pub fn persist_to(&self, path: PathBuf) -> anyhow::Result<()> {
        let saved: SavedSettings = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| anyhow::anyhow!("parse {}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => SavedSettings::default(),
            Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
        };
        if let Some(p) = saved.issuance_paused {
            self.issuance_paused.store(p, Ordering::Relaxed);
        }
        if let Some(bps) = saved.markup_bps {
            if let Err(e) = self.store_markup_bps(bps) {
                tracing::warn!(path = %path.display(), "ignoring saved markup: {e}");
            }
        }
        if let Some(j) = saved.heat_j_per_th {
            if let Err(e) = self.store_heat_j_per_th(j) {
                tracing::warn!(path = %path.display(), "ignoring saved heat J/TH: {e}");
            }
        }
        if let Some(m) = saved.fixed_msat_per_pih {
            if let Err(e) = self.store_fixed_msat_per_pih(m) {
                tracing::warn!(path = %path.display(), "ignoring saved fixed price: {e}");
            }
        }
        for url in saved.trusted_sat_mints.unwrap_or_default() {
            if let Err(e) = self.store_trusted_sat_mint(&url) {
                tracing::warn!(path = %path.display(), "ignoring saved trusted sat mint: {e}");
            }
        }
        for url in saved.trusted_ehash_mints.unwrap_or_default() {
            if let Err(e) = self.store_trusted_ehash_mint(&url) {
                tracing::warn!(path = %path.display(), "ignoring saved ehash pool: {e}");
            }
        }
        for url in saved.ehash_mints_off.unwrap_or_default() {
            if self.trusted_ehash_mint(&url).is_some() {
                continue;
            }
            if let Err(e) = list_add(
                &self.ehash_mints_off,
                &url,
                MAX_TRUSTED_EHASH_MINTS,
                "ehash pools",
            ) {
                tracing::warn!(path = %path.display(), "ignoring saved ehash pool: {e}");
            }
        }
        if let Some(n) = saved.sat_melt_at_sats {
            if let Err(e) = self.store_sat_melt_at_sats(Some(n)) {
                tracing::warn!(path = %path.display(), "ignoring saved sat melt threshold: {e}");
            }
        }
        for (worker, j) in saved.rig_j_per_th.unwrap_or_default() {
            if let Err(e) = self.rig_efficiency.set(&worker, Some(j)) {
                tracing::warn!(path = %path.display(), "ignoring saved rig efficiency: {e}");
            }
        }
        if let Some(p) = saved.expired_pool {
            *self.expired_pool.lock().unwrap() = Some(p);
        }
        if let Some(p) = saved.default_pool {
            match p.check() {
                Ok(_) => *self.default_pool.lock().unwrap() = Some(p),
                Err(e) => {
                    tracing::warn!(path = %path.display(), "ignoring saved default pool: {e}")
                }
            }
        }
        if let Some(h) = saved.rig_secret_sha256 {
            match check_secret_hash(&h) {
                Some(h) => *self.rig_secret_sha256.lock().unwrap() = Some(h),
                None => tracing::warn!(path = %path.display(), "ignoring saved rig secret hash"),
            }
        }
        if let Some(on) = saved.ehash_reserve {
            self.ehash_reserve.store(on, Ordering::Relaxed);
        }
        if let Some(h) = saved.epoch_end_pause_hours {
            if let Err(e) = self.store_epoch_end_pause_hours(h) {
                tracing::warn!(path = %path.display(), "ignoring saved epoch end pause: {e}");
            }
        }
        if let Some(on) = saved.reserve_public {
            self.reserve_public.store(on, Ordering::Relaxed);
        }
        for name in self.terms.load_saved(&saved.terms) {
            tracing::warn!(path = %path.display(), "ignoring saved terms value {name}");
        }
        if let Some(d) = saved.rig_session_keep_days {
            if let Err(e) = crate::telemetry::set_session_keep_days(d) {
                tracing::warn!(path = %path.display(), "ignoring saved rig session period: {e}");
            }
        }
        match saved.price_source.as_deref().map(PriceMode::parse) {
            None => {}
            Some(Some(mode)) => {
                if let Err(e) = self.store_price_mode(mode) {
                    tracing::warn!(path = %path.display(), "ignoring saved price source: {e}");
                }
            }
            Some(None) => {
                tracing::warn!(path = %path.display(), "ignoring unknown saved price source")
            }
        }
        tracing::info!(
            path = %path.display(),
            issuance_paused = self.issuance_paused(),
            markup_bps = self.markup_bps(),
            price_source = self.price_mode().as_str(),
            fixed_msat_per_pih = ?self.fixed_msat_per_pih(),
            heat_j_per_th = self.heat_j_per_th(),
            trusted_sat_mints = ?self.trusted_sat_mints(),
            trusted_ehash_mints = ?self.trusted_ehash_mints(),
            sat_melt_at_sats = ?self.sat_melt_at_sats(),
            rigs_with_efficiency = self.rig_efficiency.stated().len(),
            "operator settings"
        );
        *self.settings_path.lock().unwrap() = Some(path);
        Ok(())
    }

    /// Write the current settings to the settings file, if there is one.
    fn save(&self) {
        let guard = self.settings_path.lock().unwrap();
        let Some(path) = guard.as_ref() else { return };
        let s = SavedSettings {
            issuance_paused: Some(self.issuance_paused()),
            markup_bps: Some(self.markup_bps()),
            heat_j_per_th: Some(self.heat_j_per_th()),
            price_source: Some(self.price_mode().as_str().into()),
            fixed_msat_per_pih: self.fixed_msat_per_pih(),
            trusted_sat_mints: Some(self.trusted_sat_mints()),
            trusted_ehash_mints: Some(self.trusted_ehash_mints()),
            ehash_mints_off: Some(self.ehash_mints_off()),
            sat_melt_at_sats: self.sat_melt_at_sats(),
            rig_j_per_th: Some(self.rig_efficiency.stated()).filter(|m| !m.is_empty()),
            expired_pool: self.expired_pool.lock().unwrap().clone(),
            default_pool: self.default_pool.lock().unwrap().clone(),
            rig_secret_sha256: self.rig_secret_sha256.lock().unwrap().clone(),
            ehash_reserve: Some(self.ehash_reserve()),
            reserve_public: Some(self.reserve_public()),
            rig_session_keep_days: Some(crate::telemetry::session_keep_days()),
            terms: self.terms.saved(),
            epoch_end_pause_hours: Some(self.epoch_end_pause_hours()),
        };
        let tmp = path.with_extension("json.tmp");
        let r = serde_json::to_vec_pretty(&s)
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(&tmp, b))
            .and_then(|_| std::fs::rename(&tmp, path));
        if let Err(e) = r {
            tracing::warn!(path = %path.display(), error = %e, "could not save operator settings");
        }
    }
    /// The designated pool for expired epochs and where it comes from
    /// (`"settings"`: the operator set it; `"env"`: the environment's).
    pub fn expired_pool(&self) -> Option<(ExpiredPoolSetting, &'static str)> {
        if let Some(p) = self.expired_pool.lock().unwrap().clone() {
            return Some((p, "settings"));
        }
        self.expired_pool_env
            .lock()
            .unwrap()
            .clone()
            .map(|p| (p, "env"))
    }
    /// The default pool and where it comes from (`"settings"`: the
    /// operator set it; `"env"`: the environment's).
    pub fn default_pool(&self) -> Option<(DefaultPoolSetting, &'static str)> {
        if let Some(p) = self.default_pool.lock().unwrap().clone() {
            return Some((p, "settings"));
        }
        self.default_pool_env
            .lock()
            .unwrap()
            .clone()
            .map(|p| (p, "env"))
    }
    /// The default pool from the environment, the starting value.
    pub fn set_default_pool_env(&self, p: Option<DefaultPoolSetting>) {
        *self.default_pool_env.lock().unwrap() = p;
    }
    /// The environment's default pool.
    pub fn default_pool_env(&self) -> Option<DefaultPoolSetting> {
        self.default_pool_env.lock().unwrap().clone()
    }
    /// Save the operator's default pool (`None`: back to the
    /// environment's), and save. Applying it is the router's job.
    pub fn set_default_pool(&self, p: Option<DefaultPoolSetting>) {
        *self.default_pool.lock().unwrap() = p;
        self.save();
    }
    /// The rig secret's SHA-256 and where it comes from (`"settings"`:
    /// the operator set it; `"env"`: the environment's).
    pub fn rig_secret(&self) -> Option<(String, &'static str)> {
        if let Some(h) = self.rig_secret_sha256.lock().unwrap().clone() {
            return Some((h, "settings"));
        }
        self.rig_secret_env
            .lock()
            .unwrap()
            .clone()
            .map(|h| (h, "env"))
    }
    /// The environment's rig secret hash, the starting value.
    pub fn set_rig_secret_env(&self, h: Option<String>) {
        *self.rig_secret_env.lock().unwrap() = h;
    }
    /// Save the operator's rig secret hash (`None`: back to the
    /// environment's). Applying it is the router's job.
    pub fn set_rig_secret(&self, h: Option<String>) {
        *self.rig_secret_sha256.lock().unwrap() = h;
        self.save();
    }
    /// Whether the ehash reserve is on.
    pub fn ehash_reserve(&self) -> bool {
        self.ehash_reserve.load(Ordering::Relaxed)
    }
    /// Turn the ehash reserve on or off, and save.
    pub fn set_ehash_reserve(&self, on: bool) {
        self.ehash_reserve.store(on, Ordering::Relaxed);
        self.save();
    }
    /// Whether `GET /v1/hashu/reserve` answers.
    pub fn reserve_public(&self) -> bool {
        self.reserve_public.load(Ordering::Relaxed)
    }
    /// Publish the reserve's view or stop, and save.
    pub fn set_reserve_public(&self, on: bool) {
        self.reserve_public.store(on, Ordering::Relaxed);
        self.save();
    }
    /// Keep ended rig sessions (with their IP addresses) `days` days, and
    /// save.
    pub fn set_rig_session_keep_days(&self, days: u64) -> Result<(), String> {
        crate::telemetry::set_session_keep_days(days)?;
        self.save();
        Ok(())
    }
    /// The designated pool from the environment, the starting value.
    pub fn set_expired_pool_env(&self, p: Option<ExpiredPoolSetting>) {
        *self.expired_pool_env.lock().unwrap() = p;
    }
    /// Save the operator's designated pool (it wins over the environment's
    /// from now on). Applying it is [`crate::expired::apply`]'s job.
    pub fn set_expired_pool(&self, p: ExpiredPoolSetting) {
        *self.expired_pool.lock().unwrap() = Some(p);
        self.save();
    }
    /// State (or with `None` clear) J/TH for several workers at once, and
    /// save. All or nothing.
    pub fn set_rig_efficiency(&self, changes: &[(String, Option<f64>)]) -> Result<(), String> {
        self.rig_efficiency.set_many(changes)?;
        self.save();
        Ok(())
    }
    pub fn issuance_paused(&self) -> bool {
        self.issuance_paused.load(Ordering::Relaxed)
    }
    /// Apply the epoch end pause to the operator mint's `epochs`. Once, at
    /// start-up.
    pub fn attach_epochs(&self, epochs: Arc<Epochs>) {
        let _ = epochs.set_close_hours(self.epoch_end_pause_hours());
        let _ = self.epochs.set(epochs);
    }
    /// Hours before an epoch ends when its own vouchers stop selling.
    pub fn epoch_end_pause_hours(&self) -> f64 {
        f64::from_bits(self.epoch_end_pause_hours.load(Ordering::Relaxed))
    }
    pub fn set_epoch_end_pause_hours(&self, hours: f64) -> Result<(), String> {
        self.store_epoch_end_pause_hours(hours)?;
        self.save();
        Ok(())
    }
    fn store_epoch_end_pause_hours(&self, hours: f64) -> Result<(), String> {
        hashu_mint::epoch::check_close_hours(hours)?;
        if let Some(e) = self.epochs.get() {
            e.set_close_hours(hours)?;
        }
        self.epoch_end_pause_hours
            .store(hours.to_bits(), Ordering::Relaxed);
        Ok(())
    }
    pub fn epochs_on(&self) -> bool {
        self.epochs.get().is_some()
    }
    /// Why the current epoch's vouchers don't sell now, if they don't (see
    /// [`Epochs::current_sales_closed`]).
    pub fn current_epoch_closed(&self) -> Option<String> {
        self.epochs.get()?.current_sales_closed()
    }
    pub fn set_issuance_paused(&self, paused: bool) {
        self.issuance_paused.store(paused, Ordering::Relaxed);
        self.save();
    }
    pub fn markup_bps(&self) -> i64 {
        self.markup_bps.load(Ordering::Relaxed)
    }
    pub fn set_markup_bps(&self, bps: i64) -> Result<(), String> {
        self.store_markup_bps(bps)?;
        self.save();
        Ok(())
    }
    fn store_markup_bps(&self, bps: i64) -> Result<(), String> {
        if !(MIN_MARKUP_BPS..=MAX_MARKUP_BPS).contains(&bps) {
            return Err(format!(
                "markup_bps must be between {MIN_MARKUP_BPS} and {MAX_MARKUP_BPS}"
            ));
        }
        self.markup_bps.store(bps, Ordering::Relaxed);
        Ok(())
    }
    /// Set the live price source market mode follows. Once, at start-up.
    pub fn set_market(&self, market: MarketSource) {
        let _ = self.market.set(market);
    }
    /// The live price source, if there is one.
    pub fn market_oracle(&self) -> Option<Arc<dyn HashpriceOracle + Send + Sync>> {
        self.market.get().map(|m| m.oracle.clone())
    }
    /// The live price source's name (`mrr`, `esplora`), if there is one.
    pub fn market_name(&self) -> Option<&'static str> {
        self.market.get().map(|m| m.name)
    }
    /// The live market price now, before markup, in msat per PiH.
    pub fn market_msat_per_pih(&self) -> Option<f64> {
        self.market
            .get()
            .and_then(|m| m.oracle.sample_at(SystemTime::now()))
            .map(msat_per_pih_from_sats_per_ths)
    }
    /// Where the price comes from now. The daemon starts a mine without a
    /// market source (`--price fixed`) in fixed mode, and it stays there.
    pub fn price_mode(&self) -> PriceMode {
        match self.price_mode.load(Ordering::Relaxed) {
            x if x == PriceMode::Fixed as u8 => PriceMode::Fixed,
            x if x == PriceMode::Rental as u8 => PriceMode::Rental,
            x if x == PriceMode::Planned as u8 => PriceMode::Planned,
            _ => PriceMode::Market,
        }
    }
    /// What the running rentals cost now, before markup, in msat per PiH
    /// (see [`CapacityBook::rental_cost_sats_per_th`]).
    pub fn rental_msat_per_pih(&self) -> Option<f64> {
        self.capacity
            .rental_cost_sats_per_th(now_ms())
            .map(msat_per_pih_from_sats_per_ths)
    }
    /// Set where the planned price comes from. Once, at start-up.
    pub fn set_planned_price(&self, f: PlannedPriceFn) {
        let _ = self.planned.0.set(f);
    }
    /// What the rental planner would pay now for the rentals a purchase of
    /// `tih` redeemed at once needs, before markup, in msat per PiH.
    pub fn planned_msat_per_pih(&self, tih: f64) -> Option<f64> {
        self.planned.0.get().and_then(|f| f(tih))
    }
    /// The fixed price in msat per PiH, if one is set.
    pub fn fixed_msat_per_pih(&self) -> Option<f64> {
        let v = f64::from_bits(self.fixed_msat_per_pih.load(Ordering::Relaxed));
        (v > 0.0).then_some(v)
    }
    /// Change the price source and/or the fixed price together, so a switch
    /// to fixed can carry its price. Checked before anything changes.
    pub fn set_price(&self, mode: Option<PriceMode>, fixed: Option<f64>) -> Result<(), String> {
        if let Some(m) = fixed {
            check_fixed_msat_per_pih(m)?;
        }
        if let Some(mode) = mode {
            if mode == PriceMode::Market && self.market.get().is_none() {
                return Err("this mine has no market price source (HASHU_PRICE=fixed)".into());
            }
            if mode == PriceMode::Fixed && fixed.is_none() && self.fixed_msat_per_pih().is_none() {
                return Err("set a fixed price (fixed_msat_per_pih) to sell at".into());
            }
        }
        if let Some(m) = fixed {
            self.store_fixed_msat_per_pih(m)?;
        }
        if let Some(mode) = mode {
            self.store_price_mode(mode)?;
        }
        self.save();
        Ok(())
    }
    /// The command-line defaults: `--price fixed` and `--msat-per-pih`.
    /// Call before [`MintControls::persist_to`] so saved choices win.
    pub fn set_price_defaults(&self, fixed: bool, msat_per_pih: Option<f64>) -> Result<(), String> {
        if let Some(m) = msat_per_pih {
            self.store_fixed_msat_per_pih(m)?;
        }
        let mode = if fixed {
            PriceMode::Fixed
        } else {
            PriceMode::Market
        };
        self.price_mode.store(mode as u8, Ordering::Relaxed);
        Ok(())
    }
    fn store_fixed_msat_per_pih(&self, m: f64) -> Result<(), String> {
        check_fixed_msat_per_pih(m)?;
        self.fixed_msat_per_pih
            .store(m.to_bits(), Ordering::Relaxed);
        Ok(())
    }
    fn store_price_mode(&self, mode: PriceMode) -> Result<(), String> {
        if mode == PriceMode::Fixed && self.fixed_msat_per_pih().is_none() {
            return Err("no fixed price set".into());
        }
        if mode == PriceMode::Market && self.market.get().is_none() {
            return Err("no market price source".into());
        }
        self.price_mode.store(mode as u8, Ordering::Relaxed);
        Ok(())
    }
    /// Held sats per trusted mint that start a batch melt to the mine's
    /// node. `None`: the mine holds nothing and melts every payment at once.
    pub fn sat_melt_at_sats(&self) -> Option<u64> {
        *self.sat_melt_at_sats.lock().unwrap()
    }
    /// Set (or clear, with `None`) the batch melt threshold.
    pub fn set_sat_melt_at_sats(&self, sats: Option<u64>) -> Result<(), String> {
        self.store_sat_melt_at_sats(sats)?;
        self.save();
        Ok(())
    }
    fn store_sat_melt_at_sats(&self, sats: Option<u64>) -> Result<(), String> {
        if let Some(n) = sats {
            if !(1..=MAX_SAT_MELT_AT_SATS).contains(&n) {
                return Err(format!(
                    "the melt threshold must be 1 to {MAX_SAT_MELT_AT_SATS} sats"
                ));
            }
        }
        *self.sat_melt_at_sats.lock().unwrap() = sats;
        Ok(())
    }
    /// Sat mints whose ecash the mine takes as payment, in the order the
    /// operator added them.
    pub fn trusted_sat_mints(&self) -> Vec<String> {
        self.trusted_sat_mints.lock().unwrap().clone()
    }
    /// Whether `url` (any spelling of it) is a trusted sat mint.
    pub fn trusts_sat_mint(&self, url: &str) -> bool {
        normalize_mint_url(url).is_ok_and(|u| self.trusted_sat_mints.lock().unwrap().contains(&u))
    }
    /// Trust `url`'s sat ecash as payment. Returns the URL as stored, or
    /// why not. Checks the URL's shape only: the operator API checks the
    /// mint itself first ([`crate::sat_mints::check_sat_mint`]).
    pub fn add_trusted_sat_mint(&self, url: &str) -> Result<String, String> {
        let u = self.store_trusted_sat_mint(url)?;
        self.save();
        Ok(u)
    }
    /// Stop trusting `url`. Returns whether it was trusted.
    pub fn remove_trusted_sat_mint(&self, url: &str) -> bool {
        let removed = list_remove(&self.trusted_sat_mints, url);
        if removed {
            self.save();
        }
        removed
    }
    fn store_trusted_sat_mint(&self, url: &str) -> Result<String, String> {
        list_add(
            &self.trusted_sat_mints,
            url,
            MAX_TRUSTED_SAT_MINTS,
            "trusted sat mints",
        )
    }
    /// Ehash pools whose ehash the mine swaps for TiH, in the order the
    /// operator added them.
    pub fn trusted_ehash_mints(&self) -> Vec<String> {
        self.trusted_ehash_mints.lock().unwrap().clone()
    }
    /// The trusted ehash pool `url` names (any spelling of it), as stored.
    pub fn trusted_ehash_mint(&self, url: &str) -> Option<String> {
        let u = normalize_mint_url(url).ok()?;
        self.trusted_ehash_mints
            .lock()
            .unwrap()
            .contains(&u)
            .then_some(u)
    }
    /// Swap `url`'s ehash for TiH. Returns the URL as stored, or why not.
    /// Checks the URL's shape only: the operator API checks the pool
    /// itself first ([`crate::ehash_swap::check_ehash_mint`]).
    pub fn add_trusted_ehash_mint(&self, url: &str) -> Result<String, String> {
        let u = self.store_trusted_ehash_mint(url)?;
        list_remove(&self.ehash_mints_off, &u);
        self.save();
        Ok(u)
    }
    /// Stop swapping `url`'s ehash; it stays listed, switched off (see
    /// [`Self::ehash_mints_off`]). Returns whether it was on.
    pub fn remove_trusted_ehash_mint(&self, url: &str) -> bool {
        let removed = list_remove(&self.trusted_ehash_mints, url);
        if removed {
            if let Ok(u) = normalize_mint_url(url) {
                let _ = list_add(
                    &self.ehash_mints_off,
                    &u,
                    MAX_TRUSTED_EHASH_MINTS,
                    "ehash pools",
                );
            }
            self.save();
        }
        removed
    }
    /// Ehash pools switched off: listed, their ehash not swapped.
    pub fn ehash_mints_off(&self) -> Vec<String> {
        self.ehash_mints_off.lock().unwrap().clone()
    }
    /// Drop `url` from the ehash pools altogether, on or off. Returns
    /// whether it was listed.
    pub fn forget_ehash_mint(&self, url: &str) -> bool {
        let on = list_remove(&self.trusted_ehash_mints, url);
        let off = list_remove(&self.ehash_mints_off, url);
        if on || off {
            self.save();
        }
        on || off
    }
    fn store_trusted_ehash_mint(&self, url: &str) -> Result<String, String> {
        list_add(
            &self.trusted_ehash_mints,
            url,
            MAX_TRUSTED_EHASH_MINTS,
            "ehash pools",
        )
    }
    /// J/TH assumed for rigs whose name does not name a known model.
    pub fn heat_j_per_th(&self) -> f64 {
        f64::from_bits(self.heat_j_per_th.load(Ordering::Relaxed))
    }
    pub fn set_heat_j_per_th(&self, j: f64) -> Result<(), String> {
        self.store_heat_j_per_th(j)?;
        self.save();
        Ok(())
    }
    fn store_heat_j_per_th(&self, j: f64) -> Result<(), String> {
        if !HEAT_J_PER_TH_RANGE.contains(&j) {
            return Err(format!(
                "heat_j_per_th must be between {} and {} J/TH",
                HEAT_J_PER_TH_RANGE.start(),
                HEAT_J_PER_TH_RANGE.end()
            ));
        }
        self.heat_j_per_th.store(j.to_bits(), Ordering::Relaxed);
        Ok(())
    }
}

/// Add `url` (normalized) to `list`, at most `max` entries.
fn list_add(
    list: &Mutex<Vec<String>>,
    url: &str,
    max: usize,
    what: &str,
) -> Result<String, String> {
    let u = normalize_mint_url(url)?;
    let mut list = list.lock().unwrap();
    if list.contains(&u) {
        return Ok(u);
    }
    if list.len() >= max {
        return Err(format!("at most {max} {what}"));
    }
    list.push(u.clone());
    Ok(u)
}

/// Take `url` (any spelling) out of `list`. Whether it was there.
fn list_remove(list: &Mutex<Vec<String>>, url: &str) -> bool {
    let Ok(u) = normalize_mint_url(url) else {
        return false;
    };
    let mut list = list.lock().unwrap();
    let before = list.len();
    list.retain(|x| *x != u);
    list.len() != before
}

/// `url` as cdk spells a mint URL (no trailing slash, lowercase host), so
/// one mint is one entry however the operator typed it. http(s) only.
pub fn normalize_mint_url(url: &str) -> Result<String, String> {
    let url = url.trim();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("a mint URL starts with https://".into());
    }
    cdk::mint_url::MintUrl::from_str(url)
        .map(|u| u.to_string())
        .map_err(|e| format!("not a mint URL: {e}"))
}

fn check_fixed_msat_per_pih(m: f64) -> Result<(), String> {
    if !FIXED_MSAT_PER_PIH_RANGE.contains(&m) {
        return Err(format!(
            "fixed_msat_per_pih must be between {} and {} msat per PiH",
            FIXED_MSAT_PER_PIH_RANGE.start(),
            FIXED_MSAT_PER_PIH_RANGE.end()
        ));
    }
    Ok(())
}

/// The hashprice every rail priced from the market follows: the operator's
/// fixed price in fixed mode, else the live source, with the fixed price
/// covering while the source has no fresh sample.
#[derive(Debug, Clone)]
pub struct ControlledOracle(pub Arc<MintControls>);

impl ControlledOracle {
    fn fixed(&self) -> Option<f64> {
        self.0
            .fixed_msat_per_pih()
            .map(|m| m / msat_per_pih_from_sats_per_ths(1.0))
    }
}

impl ControlledOracle {
    /// In rental mode (and planned mode, where the planner would rent
    /// nothing), what the running rentals cost, in sats per TH.
    fn rental(&self) -> Option<f64> {
        matches!(self.0.price_mode(), PriceMode::Rental | PriceMode::Planned)
            .then(|| self.0.capacity.rental_cost_sats_per_th(now_ms()))
            .flatten()
    }
}

impl HashpriceOracle for ControlledOracle {
    fn sample_at(&self, t: SystemTime) -> Option<f64> {
        if self.0.price_mode() == PriceMode::Fixed {
            return self.fixed();
        }
        if let Some(c) = self.rental() {
            return Some(c);
        }
        self.0
            .market
            .get()
            .and_then(|m| m.oracle.sample_at(t))
            .or_else(|| self.fixed())
    }
    fn latest(&self) -> Option<HashpriceSample> {
        let fixed = || {
            self.fixed()
                .map(|p| HashpriceSample::from_sats_per_ths(SystemTime::now(), p))
        };
        if self.0.price_mode() == PriceMode::Fixed {
            return fixed();
        }
        if let Some(c) = self.rental() {
            return Some(HashpriceSample::from_sats_per_ths(SystemTime::now(), c));
        }
        self.0
            .market
            .get()
            .and_then(|m| m.oracle.latest())
            .or_else(fixed)
    }
}

/// A rail's pricer under operator control: refuses while issuance is
/// paused or the amount exceeds the TiH the rented hashrate can still
/// deliver, and applies the live markup on top of the base price. A rail
/// priced from the hashprice (Lightning, or stablecoins converted from it)
/// takes no markup at a fixed price: the operator typed the exact price.
pub struct ControlledPricer {
    inner: Arc<dyn TihPricer>,
    controls: Arc<MintControls>,
    /// False for a rail with its own fixed price (`--usdt-per-pih`).
    follows_hashprice: bool,
    /// Lightning: fills quotes from shared mine miners' offers too.
    sells_offers: bool,
}

impl fmt::Debug for ControlledPricer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlledPricer")
            .field("inner", &self.inner)
            .field("controls", &self.controls)
            .finish()
    }
}

impl ControlledPricer {
    pub fn new(inner: Arc<dyn TihPricer>, controls: Arc<MintControls>) -> Self {
        Self {
            inner,
            controls,
            follows_hashprice: true,
            sells_offers: false,
        }
    }

    /// Fill mint quotes from shared mine miners' offers as well as the
    /// mine's own stock ([`TihPricer::price_quote`]). Only for a rail in
    /// sats whose issuer records the miners' sales (Lightning).
    pub fn selling_offers(mut self) -> Self {
        self.sells_offers = true;
        self
    }

    /// A rail with its own fixed price: the markup always applies.
    pub fn own_price(inner: Arc<dyn TihPricer>, controls: Arc<MintControls>) -> Self {
        Self {
            follows_hashprice: false,
            ..Self::new(inner, controls)
        }
    }

    /// What `amount_tih` would cost now, ignoring a pause.
    pub fn quote(&self, amount_tih: u64) -> Result<u64, PricingError> {
        self.quote_as(amount_tih, amount_tih)
    }

    /// What `amount_tih` would cost at the price of a purchase of
    /// `priced_as` TiH (the planned price depends on purchase size).
    fn quote_as(&self, amount_tih: u64, priced_as: u64) -> Result<u64, PricingError> {
        let base = self.inner.price(amount_tih)?;
        if self.follows_hashprice && self.controls.price_mode() == PriceMode::Fixed {
            return Ok(base.max(1));
        }
        let factor = (1.0 + self.controls.markup_bps() as f64 / 10_000.0)
            * self.planned_ratio(priced_as).unwrap_or(1.0);
        // Less a hair first, so float noise doesn't add a sat.
        let exact = base as f64 * factor;
        let price = (exact - exact.abs() * 1e-12).ceil();
        if !price.is_finite() || price >= u64::MAX as f64 {
            return Err(PricingError::Overflow(amount_tih));
        }
        // Never bill zero: that would mint for free.
        Ok((price as u64).max(1))
    }
}

impl ControlledPricer {
    /// In planned mode, the planner's price for `amount_tih` over the
    /// price the rail's base follows (running rentals, market, fixed), so
    /// every rail priced from the hashprice scales the same. `None`: the
    /// base price stands (no planned price, a rail with its own price, or
    /// a future epoch, which nobody redeems right after buying).
    fn planned_ratio(&self, amount_tih: u64) -> Option<f64> {
        if !self.follows_hashprice
            || self.controls.price_mode() != PriceMode::Planned
            || crate::epochs::FUTURE_EPOCH_QUOTE.try_with(|_| ()).is_ok()
        {
            return None;
        }
        let planned = self.controls.planned_msat_per_pih(amount_tih as f64)?;
        let follows = ControlledOracle(self.controls.clone())
            .sample_at(SystemTime::now())
            .map(msat_per_pih_from_sats_per_ths)?;
        (follows > 0.0 && planned > 0.0).then_some(planned / follows)
    }
}

impl TihPricer for ControlledPricer {
    fn price(&self, amount_tih: u64) -> Result<u64, PricingError> {
        if self.controls.issuance_paused() {
            return Err(PricingError::Paused);
        }
        // A future-epoch purchase sells against that epoch's capacity,
        // checked by the epoch endpoint (#126), not the live stock.
        if crate::epochs::FUTURE_EPOCH_QUOTE.try_with(|_| ()).is_err() {
            if let Some(why) = self.controls.current_epoch_closed() {
                return Err(PricingError::EpochEnding(why));
            }
            self.controls.capacity.check(amount_tih, now_ms())?;
        }
        self.quote(amount_tih)
    }

    /// With shared mine offers to sell from, fill from the cheapest price
    /// up: the mine's own stock at its price, each miner at its ask plus
    /// the markup. Otherwise [`Self::price`].
    fn price_quote(&self, amount_tih: u64) -> Result<Priced, PricingError> {
        let own = || {
            Ok(Priced {
                price: self.price(amount_tih)?,
                fills: Vec::new(),
            })
        };
        if !self.sells_offers || crate::epochs::FUTURE_EPOCH_QUOTE.try_with(|_| ()).is_ok() {
            return own();
        }
        if self.controls.issuance_paused() {
            return Err(PricingError::Paused);
        }
        if let Some(why) = self.controls.current_epoch_closed() {
            return Err(PricingError::EpochEnding(why));
        }
        let now = now_ms();
        let Some(miners) = self
            .controls
            .offers
            .get()
            .and_then(|s| s.fresh_views(now))
            .map(|v| {
                v.into_iter()
                    .filter(|v| v.available_tih > 0)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
        else {
            return own();
        };
        let stock = self.quote(TIH_PER_EIH).ok().map(|per_eih| {
            let left = self
                .controls
                .capacity
                .snapshot(now)
                .available_tih
                .unwrap_or(u64::MAX);
            (per_eih, left)
        });
        let Some(f) = hashu_mint::offers::fill_with_stock(
            &miners,
            self.controls.markup_bps(),
            stock,
            amount_tih,
        ) else {
            let available = miners
                .iter()
                .map(|v| v.available_tih)
                .chain(stock.map(|(_, l)| l))
                .fold(0u64, u64::saturating_add);
            return Err(PricingError::SoldOut {
                requested: amount_tih,
                available,
            });
        };
        Ok(Priced {
            price: f.msat.div_ceil(1000).max(1),
            fills: f.fills,
        })
    }
}

/// Current Lightning price in msat per PiH, from a pricer that bills sats:
/// the sats for 1,000 PiH are the msat for one (#90).
pub fn msat_per_pih(sats: &ControlledPricer) -> Option<u64> {
    sats.quote(1_000 * TIH_PER_PIH).ok()
}

/// The Lightning price by purchase size, from a pricer that bills sats:
/// `[{ "up_to_tih": n | null, "msat_per_pih": m }]`, smallest first. A
/// purchase pays the first tier whose `up_to_tih` is at least its amount
/// (the last, `null`, has no cap). One tier unless the price is planned
/// ([`PriceMode::Planned`]); empty with no price.
pub fn msat_tiers(sats: &ControlledPricer) -> Vec<Value> {
    tiers(sats, 1_000, "msat_per_pih", |q| json!(q))
}

/// [`msat_tiers`] for a stablecoin rail, from a pricer that bills
/// micro-dollars: `[{ "up_to_tih", "usdt_per_pih" }]`.
pub fn usdt_tiers(micro: &ControlledPricer) -> Vec<Value> {
    tiers(micro, 1_000_000, "usdt_per_pih", |q| json!(q as f64 / 1e12))
}

/// Price tiers: `pih` PiH quoted at each planned size (so the quote is
/// the price per PiH in the rail's unit), merged where equal.
fn tiers(p: &ControlledPricer, pih: u64, key: &str, price: fn(u64) -> Value) -> Vec<Value> {
    let at = |tih: u64| p.quote_as(pih * TIH_PER_PIH, tih).ok();
    let mut tiers: Vec<(u64, u64)> = Vec::new();
    let planned = p.follows_hashprice && p.controls.price_mode() == PriceMode::Planned;
    if planned {
        for size in hashu_mint::autorent::PRICE_SIZES_PIH {
            let tih = size as u64 * TIH_PER_PIH;
            let Some(q) = at(tih) else {
                return Vec::new();
            };
            match tiers.last_mut() {
                Some(last) if last.1 == q => last.0 = tih,
                _ => tiers.push((tih, q)),
            }
        }
    } else if let Some(q) = at(1_000 * TIH_PER_PIH) {
        tiers.push((u64::MAX, q));
    }
    let n = tiers.len();
    tiers
        .into_iter()
        .enumerate()
        .map(|(i, (up_to, q))| {
            let mut t = json!({ "up_to_tih": (i + 1 < n).then_some(up_to) });
            t[key] = price(q);
            t
        })
        .collect()
}

/// Current stablecoin price in dollars per PiH, from a pricer that bills
/// micro-dollars (priced over a million PiH to keep the precision).
pub fn usdt_per_pih(micro: &ControlledPricer) -> Option<f64> {
    micro
        .quote(1_000_000 * TIH_PER_PIH)
        .ok()
        .map(|m| m as f64 / 1e12)
}

/// Facts about the daemon that do not change while it runs.
#[derive(Debug, Clone, Default)]
pub struct DaemonInfo {
    pub name: String,
    pub mint_listen: String,
    pub mint_url: Option<String>,
    pub stratum_bind: String,
    /// The public address miners connect to (`HASHU_STRATUM_URL`).
    pub stratum: Option<crate::stratum_addr::StratumAddr>,
    pub rails: Vec<String>,
    pub min_redeem_tih: u64,
    pub max_tih: u64,
}

/// Everything the operator API reads.
pub struct OperatorState {
    pub mint: Arc<Mint>,
    pub control: ControlState,
    pub meter: Arc<HashrateMeter>,
    pub controls: Arc<MintControls>,
    /// Lightning price, in sats.
    pub sats: Option<Arc<ControlledPricer>>,
    /// Tether price, in micro-USDT.
    pub usdt: Option<Arc<ControlledPricer>>,
    pub info: DaemonInfo,
    pub started_ms: u64,
    /// For the operator's test mint and one-click redeem.
    pub checkout: Arc<CheckoutState>,
    /// Hosted-mint waitlist (`--waitlist`), listed at `/waitlist`.
    pub waitlist: Option<Arc<crate::waitlist::Waitlist>>,
    /// MRR rental sync, whose credentials the GUI can change.
    pub mrr: Arc<crate::mrr_sync::MrrSync>,
    /// Automatic MRR renting (`/api/autorent`).
    pub autorent: Option<Arc<crate::autorent::AutoRent>>,
    /// NiceHash API key, which the GUI can set, check and clear.
    pub nicehash: Arc<crate::nicehash_settings::NiceHashSettings>,
    /// Operator login and cross-site request checks.
    pub auth: Arc<crate::operator_auth::OperatorAuth>,
    /// Hashrate planner, with epochs on (#126).
    pub planner: Option<Arc<crate::planner::Planner>>,
    /// The operator mint's record, for its direct messages (`/api/inbox`).
    pub reliability: Option<Arc<crate::reliability::Reliability>>,
    /// Hourly supply rows for the dashboard's supply charts.
    pub supply: Option<Arc<crate::supply::SupplyHistory>>,
    /// The ops database feed, for the hashrate chart's longer spans
    /// (`/api/hashrate/history`). `None` without a database: only the
    /// meter's last hour.
    pub telemetry: Option<Arc<crate::telemetry::Telemetry>>,
}

/// Largest test mint in one go: 2^22 TiH (≈ 1,281 THH).
pub const MAX_TEST_MINT_TIH: u64 = 1 << 22;

pub fn router(state: Arc<OperatorState>) -> axum::Router {
    let mut r = axum::Router::new();
    if let Some(w) = &state.waitlist {
        r = r.merge(crate::waitlist::operator_router(w.clone()));
    }
    if let Some(rel) = &state.reliability {
        // Behind the operator login below, like every other route here.
        r = r.merge(crate::inbox::router(rel.clone(), "", None));
        r = r.route("/api/inbox/send-hashes", post(send_hashes));
    }
    let auth = state.auth.clone();
    r.route("/", get(page))
        .route("/status", get(public_status))
        .route("/scan.js", get(crate::checkout::scan_js))
        .route("/api/operator", get(operator))
        .route("/api/hashrate", get(hashrate))
        .route("/api/hashrate/history", get(hashrate_history))
        .route("/api/track", get(track))
        .route("/api/controls", post(set_controls))
        .route("/api/test-mint", post(test_mint))
        .route("/api/test-redeem", post(test_redeem))
        .route("/api/capacity", get(capacity).post(set_capacity))
        .route("/api/mrr", get(mrr_status).post(set_mrr))
        .route("/api/mrr/name-workers", post(name_mrr_workers))
        .route("/api/autorent", get(autorent_status).post(set_autorent))
        .route("/api/nicehash", get(nicehash_status).post(set_nicehash))
        .route("/api/plan", get(plan_status).post(set_plan))
        .route("/api/supply", get(supply_status))
        .route("/api/sales", get(sales_status))
        .route("/api/sat-mints", get(sat_mints).post(set_sat_mints))
        .route("/api/ehash-mints", get(ehash_mints).post(set_ehash_mints))
        .route(
            "/api/rig-efficiency",
            get(rig_efficiency).post(set_rig_efficiency),
        )
        .route("/api/miner-deliveries", get(miner_deliveries))
        .route("/api/backup-now", post(backup_now))
        .route(
            "/api/offers",
            get(|State(s): State<Arc<OperatorState>>| async move {
                Json(crate::shared_mine::operator_json(&s.controls).await)
            }),
        )
        .route(
            "/api/expired-pool",
            get(expired_pool).post(set_expired_pool),
        )
        .route(
            "/api/default-pool",
            get(default_pool).post(set_default_pool),
        )
        .route("/api/rig-secret", get(rig_secret).post(set_rig_secret))
        .route("/api/expired-pool/release", post(release_expired_epoch))
        .route("/api/reserve", get(reserve).post(set_reserve))
        .route("/api/terms", get(terms_setting).post(set_terms_setting))
        .route(
            "/api/rig-sessions",
            get(rig_sessions_setting).post(set_rig_sessions_setting),
        )
        .fallback(proxy_control)
        .with_state(state)
        .layer(axum::middleware::from_fn_with_state(
            auth,
            crate::operator_auth::guard,
        ))
}

/// `GET /status`: the control API's status. Without an operator session:
/// through a reverse proxy (it sets `X-Forwarded-For`; the public
/// `/control/status` and `/operator/status` routes), only the build and
/// the live and available hashrate ([`crate::checkout::public_status_json`]),
/// nothing about redemptions; straight to the control port (the deploy
/// script's wait, the bundled MDK app) the whole status, with each
/// redemption's pool and worker left out, which name the buyer's pool
/// account.
async fn public_status(
    State(s): State<Arc<OperatorState>>,
    authed: Option<axum::Extension<crate::operator_auth::Authed>>,
    headers: HeaderMap,
) -> Response {
    let authed = authed.is_some_and(|a| a.0 .0);
    if !authed && headers.contains_key("x-forwarded-for") {
        return (
            StatusCode::OK,
            Json(crate::checkout::public_status_json(&s.checkout)),
        )
            .into_response();
    }
    let (code, mut v) = control_route("GET", "/status", &[], &s.control);
    if !authed {
        redact_status(&mut v);
    }
    let code = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (code, Json(v)).into_response()
}

/// Drop what identifies a buyer from a control `/status` body.
pub fn redact_status(v: &mut Value) {
    if let Some(list) = v.get_mut("redemptions").and_then(Value::as_array_mut) {
        for r in list {
            if let Some(o) = r.as_object_mut() {
                o.remove("pool_url");
                o.remove("worker_name");
            }
        }
    }
}

async fn page() -> Html<&'static str> {
    Html(PAGE_HTML.as_str())
}

/// Serve the proxy control API's routes unchanged.
async fn proxy_control(
    State(s): State<Arc<OperatorState>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let (code, v) = control_route(method.as_str(), uri.path(), &body, &s.control);
    let code = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (code, Json(v)).into_response()
}

/// Value of `key` in the query string.
fn query_param<'a>(uri: &'a Uri, key: &str) -> Option<&'a str> {
    uri.query()?.split('&').find_map(|kv| {
        kv.split_once('=')
            .filter(|(k, _)| *k == key)
            .map(|(_, v)| v)
    })
}

/// `GET /api/track?id=<redemption id>`: that redemption's delivered work
/// over time; without `id`, the current one.
async fn track(State(s): State<Arc<OperatorState>>, uri: Uri) -> Response {
    let t = match query_param(&uri, "id") {
        Some(id) => s.meter.tracks().into_iter().find(|t| t.id == id),
        None => s.meter.current_track(),
    };
    match t {
        Some(t) => Json(json!(t)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such redemption" })),
        )
            .into_response(),
    }
}

/// How far back `/api/hashrate` lists rig sessions.
const SESSIONS_SPAN_MS: u64 = 3_900_000;

async fn hashrate(State(s): State<Arc<OperatorState>>, uri: Uri) -> Json<Value> {
    let since = query_param(&uri, "since")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    // Rig sessions over the chart's longest span (an hour) and a bit, so
    // the page can tell a rig that was down from one that was slow.
    let (sessions, sessions_since) = match &s.control.router {
        Some(r) => {
            let from = (SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default())
            .saturating_sub(SESSIONS_SPAN_MS);
            let (v, since) = r.rig_sessions(from);
            (v, Some(since))
        }
        None => (Vec::new(), None),
    };
    Json(json!({
        "window_s": s.meter.window().as_secs_f64(),
        "samples": s.meter.samples_since(since),
        "sessions": sessions,
        "sessions_since_ms": sessions_since,
    }))
}

/// Longest span `/api/hashrate/history` serves: what the ops database
/// keeps ([`crate::telemetry::KEEP_DAYS`]).
const HISTORY_SPAN_MS: u64 = crate::telemetry::KEEP_DAYS * 86_400_000;
/// Fewest milliseconds between two history samples, so a span is at
/// most a few thousand points.
const HISTORY_MIN_STEP_MS: u64 = 1_000;
const HISTORY_MAX_POINTS: u64 = 3_000;

/// `GET /api/hashrate/history?from=<unix ms>&step=<s>`: the samples from
/// `from` on, one per `step` seconds (raised so the span is at most
/// [`HISTORY_MAX_POINTS`]), and the rig sessions in that span, for the
/// hashrate chart's spans past the last hour. From the ops database;
/// without one, the meter's last hour, thinned the same way.
async fn hashrate_history(State(s): State<Arc<OperatorState>>, uri: Uri) -> Response {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default();
    let from = query_param(&uri, "from")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
        .max(now.saturating_sub(HISTORY_SPAN_MS));
    let step_ms = query_param(&uri, "step")
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * 1000.0) as u64)
        .unwrap_or(60_000)
        .max(HISTORY_MIN_STEP_MS)
        .max(now.saturating_sub(from) / HISTORY_MAX_POINTS);
    let h = match &s.telemetry {
        Some(t) => match t.history(from, step_ms).await {
            Ok(h) => h,
            Err(e) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "error": format!("ops database: {e:#}") })),
                )
                    .into_response()
            }
        },
        None => {
            let mut samples = s.meter.samples_since(from.saturating_sub(1));
            // The first sample of each step, as the database query does.
            samples.dedup_by_key(|x| x.t_ms / step_ms);
            let (sessions, since) = match &s.control.router {
                Some(r) => r.rig_sessions(from),
                None => (Vec::new(), now),
            };
            crate::telemetry::History {
                samples,
                sessions: sessions
                    .into_iter()
                    .map(|mut x| {
                        x.ip = None;
                        x
                    })
                    .collect(),
                sessions_since: since,
            }
        }
    };
    Json(json!({
        "from_ms": from,
        "step_s": step_ms as f64 / 1000.0,
        "samples": h.samples,
        "sessions": h.sessions,
        "sessions_since_ms": h.sessions_since,
    }))
    .into_response()
}

async fn set_controls(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    if let Some(bps) = v.get("markup_bps").filter(|x| !x.is_null()) {
        let Some(bps) = bps.as_i64() else {
            return bad("markup_bps must be an integer".into());
        };
        if let Err(e) = s.controls.set_markup_bps(bps) {
            return bad(e);
        }
        tracing::info!(markup_bps = bps, "operator changed markup");
    }
    if let Some(j) = v.get("heat_j_per_th").filter(|x| !x.is_null()) {
        let Some(j) = j.as_f64() else {
            return bad("heat_j_per_th must be a number".into());
        };
        if let Err(e) = s.controls.set_heat_j_per_th(j) {
            return bad(e);
        }
        tracing::info!(heat_j_per_th = j, "operator changed heat efficiency");
    }
    let mode = match v.get("price_source").filter(|x| !x.is_null()) {
        None => None,
        Some(m) => match m.as_str().and_then(PriceMode::parse) {
            Some(m) => Some(m),
            None => {
                return bad(
                    "price_source must be \"market\", \"rental\", \"planned\" or \"fixed\"".into(),
                )
            }
        },
    };
    let fixed = match v.get("fixed_msat_per_pih").filter(|x| !x.is_null()) {
        None => None,
        Some(m) => match m.as_f64() {
            Some(m) => Some(m),
            None => return bad("fixed_msat_per_pih must be a number".into()),
        },
    };
    if mode.is_some() || fixed.is_some() {
        if let Err(e) = s.controls.set_price(mode, fixed) {
            return bad(e);
        }
        tracing::info!(
            price_source = s.controls.price_mode().as_str(),
            fixed_msat_per_pih = ?s.controls.fixed_msat_per_pih(),
            "operator changed price"
        );
    }
    if let Some(h) = v.get("epoch_end_pause_hours").filter(|x| !x.is_null()) {
        let Some(h) = h.as_f64() else {
            return bad("epoch_end_pause_hours must be a number".into());
        };
        if let Err(e) = s.controls.set_epoch_end_pause_hours(h) {
            return bad(e);
        }
        tracing::info!(hours = h, "operator changed the epoch end pause");
    }
    if let Some(p) = v.get("issuance_paused").filter(|x| !x.is_null()) {
        let Some(p) = p.as_bool() else {
            return bad("issuance_paused must be true or false".into());
        };
        s.controls.set_issuance_paused(p);
        tracing::info!(
            paused = p,
            "operator {} issuance",
            if p { "paused" } else { "resumed" }
        );
    }
    Json(controls_json(&s)).into_response()
}

/// `GET /api/rig-efficiency`: the J/TH the operator states per worker,
/// each rig the proxy has seen lately (with its measured hashrate when it
/// fills the operator's orders), and the mine's current efficiency as
/// the public `/v1/hashu/efficiency` reports it.
async fn rig_efficiency(State(s): State<Arc<OperatorState>>) -> Response {
    Json(rig_efficiency_json(&s)).into_response()
}

fn rig_efficiency_json(s: &OperatorState) -> Value {
    let eff = &s.controls.rig_efficiency;
    let stated = eff.stated();
    let reported = eff.reported();
    let router = s.checkout.router.get();
    let rates = rates_by_worker(router.map(|r| r.operator_rig_rates()).unwrap_or_default());
    // Every rig worth a row: stated, measured now, or seen lately.
    let mut names: std::collections::BTreeSet<String> = stated.keys().cloned().collect();
    names.extend(reported.keys().cloned());
    names.extend(rates.keys().cloned());
    if let Some(r) = router {
        names.extend(r.rig_work().into_iter().map(|(n, _)| n));
    }
    let rigs: Vec<Value> = names
        .into_iter()
        .map(|w| {
            let rate = rates.get(&w);
            let own = reported.get(&w);
            // Per connection: rentals sharing a name each state their own.
            let per_session = rate.map(|r| r.0 / r.1.max(1) as f64);
            json!({
                "j_per_th": stated.get(&w),
                // What the rig states for itself (`jth=`, or `w=` over its
                // measured rate); `j_per_th` wins.
                "rig_j_per_th": own.and_then(|o| o.j_per_th(per_session)),
                "rig_watts": own.and_then(|o| match o {
                    hashu_proxy::efficiency::Stated::Watts(w) => Some(*w),
                    _ => None,
                }),
                "hashrate_hs": rate.map(|r| r.0),
                // Connections measured under this worker now (rentals
                // sharing one pool profile authorize with the same name).
                "sessions": rate.map_or(0, |r| r.1),
                "worker": w,
            })
        })
        .collect();
    json!({
        "rigs": rigs,
        "current": crate::checkout::efficiency_json(&s.checkout),
        "j_per_th_min": hashu_proxy::efficiency::J_PER_TH_RANGE.start(),
        "j_per_th_max": hashu_proxy::efficiency::J_PER_TH_RANGE.end(),
    })
}

/// Measured rates per connection folded by worker: summed hashrate and
/// how many connections carry it.
fn rates_by_worker(rates: Vec<(String, f64)>) -> BTreeMap<String, (f64, usize)> {
    let mut m: BTreeMap<String, (f64, usize)> = BTreeMap::new();
    for (w, hs) in rates {
        let e = m.entry(w).or_default();
        e.0 += hs;
        e.1 += 1;
    }
    m
}

/// `POST /api/backup-now`: ask the backup job to back up now (see
/// [`crate::backups`]); answers with the backup status. 503 without an
/// ops database or while it can't be reached.
async fn backup_now(State(s): State<Arc<OperatorState>>) -> Response {
    let Some(b) = s.controls.backups.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "backups need the ops database" })),
        )
            .into_response();
    };
    let now = now_ms() as i64;
    match b.request(now).await {
        Ok(()) => Json(b.status(now).await).into_response(),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "request a backup");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "ops database unreachable" })),
            )
                .into_response()
        }
    }
}

/// `GET /api/miner-deliveries`: hashes each miner delivered, in total
/// and per redemption, most first. Hash counts are decimal strings.
async fn miner_deliveries(State(s): State<Arc<OperatorState>>) -> Response {
    let miners: Vec<Value> = s
        .controls
        .miner_deliveries
        .totals()
        .into_iter()
        .map(|t| {
            let per: serde_json::Map<String, Value> = t
                .redemptions
                .into_iter()
                .map(|(id, h)| (id, Value::String(h.to_string())))
                .collect();
            json!({
                "miner": t.miner,
                "hashes": t.hashes.to_string(),
                "redemptions": per,
            })
        })
        .collect();
    Json(json!({ "miners": miners })).into_response()
}

/// `POST /api/rig-efficiency` `{ "set": { "<worker>": J/TH | null } }`:
/// state each worker's efficiency, or stop stating it with null. All or
/// nothing. Saved with the operator settings.
async fn set_rig_efficiency(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    let Some(set) = v.get("set").and_then(Value::as_object) else {
        return bad("expected { \"set\": { \"<worker>\": J/TH or null } }".into());
    };
    let mut changes = Vec::with_capacity(set.len());
    for (worker, j) in set {
        let j = match j {
            Value::Null => None,
            j => match j.as_f64() {
                Some(j) => Some(j),
                None => return bad(format!("efficiency for {worker} must be a number or null")),
            },
        };
        changes.push((worker.clone(), j));
    }
    if let Err(e) = s.controls.set_rig_efficiency(&changes) {
        return bad(e);
    }
    tracing::info!(changes = changes.len(), "operator changed rig efficiency");
    Json(rig_efficiency_json(&s)).into_response()
}

/// `GET /api/default-pool`: where idle rigs mine and the account Hashu's
/// own rigs use there, as running (`url`, `account`, `upstream`), where it
/// comes from (`source`: `settings` or `env`) and the environment's
/// (`env`), for a reset.
async fn default_pool(State(s): State<Arc<OperatorState>>) -> Response {
    Json(default_pool_json(&s)).into_response()
}

fn default_pool_json(s: &OperatorState) -> Value {
    let set = s.controls.default_pool();
    let running = s.control.router.as_ref().map(|r| r.default_pool());
    json!({
        "url": set.as_ref().map(|(p, _)| p.url.clone()),
        "account": set.as_ref().and_then(|(p, _)| p.account.clone()),
        "source": set.as_ref().map(|(_, src)| *src),
        "upstream": running.as_ref().map(|p| p.upstream.clone()),
        "encrypted": set
            .as_ref()
            .and_then(|(p, _)| hashu_proxy::pool_check::transport_of(&p.url))
            .map(|t| t.encrypted()),
        "env": s.controls.default_pool_env(),
        "available": s.control.router.is_some(),
    })
}

/// `POST /api/default-pool` `{ "url": "stratum+ssl://…", "account": "…" | null }`
/// points idle rigs at another pool or account, with no change on the
/// rigs: those idling move in place, and Hashu's own rigs authorize as
/// `<account>.<rig>`. A field left out keeps what is set. The pool is
/// asked first (dial, subscribe, and authorize the bare account when one
/// is given). `{ "reset": true }` goes back to the environment's.
async fn set_default_pool(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    let Some(router) = s.control.router.clone() else {
        return bad("this mine runs no Stratum proxy".into());
    };
    let prev = s.controls.default_pool().map(|(p, _)| p);
    let reset = v["reset"].as_bool() == Some(true);
    let set = if reset {
        match s.controls.default_pool_env() {
            Some(p) => p,
            None => return bad("no default pool in the environment to go back to".into()),
        }
    } else {
        let url = match &v["url"] {
            Value::String(u) => u.trim().to_string(),
            Value::Null => match &prev {
                Some(p) => p.url.clone(),
                None => return bad("expected { \"url\": \"stratum+ssl://host:port\" }".into()),
            },
            _ => return bad("url must be a string".into()),
        };
        let account = match v.get("account") {
            None => prev.as_ref().and_then(|p| p.account.clone()),
            Some(Value::Null) => None,
            Some(Value::String(a)) => Some(a.clone()),
            Some(_) => return bad("account must be a string or null".into()),
        };
        DefaultPoolSetting { url, account }
    };
    let pool = match set.check() {
        Ok(p) => p,
        Err(e) => return bad(e),
    };
    let set = DefaultPoolSetting {
        account: pool.account.clone(),
        ..set
    };
    // The environment's pool is the mine's own config: not asked again.
    if !reset && prev.as_ref() != Some(&set) {
        if let Err(e) = check_default_pool(&set).await {
            return bad(e);
        }
    }
    router.set_default_pool(pool.clone());
    router.reconcile();
    s.controls.set_default_pool((!reset).then_some(set));
    tracing::info!(upstream = %pool.upstream, account = ?pool.account, reset, "operator changed the default pool");
    Json(default_pool_json(&s)).into_response()
}

/// A rig secret hash as saved: 64 hex characters, lowercase.
pub fn check_secret_hash(h: &str) -> Option<String> {
    let h = h.trim();
    (h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())).then(|| h.to_ascii_lowercase())
}

/// Longest and shortest rig secret the operator may type.
const RIG_SECRET_LEN: std::ops::RangeInclusive<usize> = 12..=128;

/// A fresh rig secret: 24 random bytes, base64url (32 characters).
fn new_rig_secret() -> String {
    use base64::Engine;
    use rand::RngCore;
    let mut b = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut b);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// `GET /api/rig-secret`: whether Hashu's rigs are told apart by a secret
/// (`set`), where it comes from (`source`: `settings`, `env` or null),
/// whether the environment has one to go back to (`env`), and how many
/// connected rigs are still on the previous one (`previous_secret_rigs`).
/// Never the secret or its hash.
async fn rig_secret(State(s): State<Arc<OperatorState>>) -> Response {
    Json(rig_secret_json(&s)).into_response()
}

fn rig_secret_json(s: &OperatorState) -> Value {
    let set = s.controls.rig_secret();
    json!({
        "set": set.is_some(),
        "source": set.as_ref().map(|(_, src)| *src),
        "env": s.controls.rig_secret_env.lock().unwrap().is_some(),
        "previous_secret_rigs": s.control.router.as_ref().map_or(0, |r| r.rigs_on_previous_secret()),
        "available": s.control.router.is_some(),
    })
}

/// `POST /api/rig-secret`: `{ "generate": true }` makes a random secret,
/// `{ "secret": "…" }` takes the operator's; either is saved only as its
/// SHA-256, applied at once, and returned (`secret`) in this answer only.
/// `{ "clear": true }` goes back to the environment's. Rigs on the secret
/// it replaces keep counting until they reconnect with the new one; with
/// `"drop_previous": true` they stop at once (a leaked secret).
async fn set_rig_secret(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    let Some(router) = s.control.router.clone() else {
        return bad("this mine runs no Stratum proxy".into());
    };
    let keep_previous = v["drop_previous"].as_bool() != Some(true);
    let changes = ["generate", "secret", "clear"]
        .iter()
        .any(|k| !v[*k].is_null());
    if !keep_previous && !changes {
        // Only drop the old secret (a leak): its rigs move off now.
        router.set_operator_secret(s.controls.rig_secret().map(|(h, _)| h), false);
        tracing::info!("operator dropped the previous rig secret");
        return Json(rig_secret_json(&s)).into_response();
    }
    let (secret, saved) = if v["clear"].as_bool() == Some(true) {
        (None, None)
    } else {
        let secret = if v["generate"].as_bool() == Some(true) {
            new_rig_secret()
        } else {
            match v["secret"].as_str().map(str::trim) {
                Some(t) if !RIG_SECRET_LEN.contains(&t.chars().count()) => {
                    return bad(format!(
                        "a rig secret is {} to {} characters",
                        RIG_SECRET_LEN.start(),
                        RIG_SECRET_LEN.end()
                    ))
                }
                // A rig password is options split at commas and spaces.
                Some(t) if t.contains(',') || t.chars().any(char::is_whitespace) => {
                    return bad("a rig secret can't hold commas or spaces".into())
                }
                Some(t) => t.to_string(),
                None => return bad(
                    "expected { \"generate\": true }, { \"secret\": \"…\" } or { \"clear\": true }"
                        .into(),
                ),
            }
        };
        let h = hashu_proxy::suppliers::secret_hash(&secret);
        (Some(secret), Some(h))
    };
    s.controls.set_rig_secret(saved);
    let running = s.controls.rig_secret().map(|(h, _)| h);
    router.set_operator_secret(running, keep_previous);
    tracing::info!(source = ?s.controls.rig_secret().map(|(_, src)| src), keep_previous, "operator changed the rig secret");
    let mut out = rig_secret_json(&s);
    if let Some(secret) = secret {
        out["secret"] = Value::String(secret);
    }
    Json(out).into_response()
}

/// Ask a new default pool before rigs go there: it must answer, and with
/// an account, accept it.
async fn check_default_pool(p: &DefaultPoolSetting) -> Result<(), String> {
    use hashu_proxy::pool_check::{check_pool, Stage};
    let worker = p.account.as_deref().unwrap_or("hashu");
    let c = check_pool(&p.url, worker, None).await;
    match c.stage {
        None => Ok(()),
        // Without an account each rig brings its own: only reachability counts.
        Some(Stage::Authorize) if p.account.is_none() => Ok(()),
        Some(Stage::Authorize) => Err(format!(
            "the pool refused account {worker}: {}",
            c.error.unwrap_or_default()
        )),
        Some(_) => Err(format!(
            "the pool did not answer: {}",
            c.error.unwrap_or_default()
        )),
    }
}

/// `GET /api/expired-pool`: the designated pool for expired epochs.
async fn expired_pool(State(s): State<Arc<OperatorState>>) -> Response {
    Json(expired_pool_json(&s).await).into_response()
}

/// The ehash a sealed epoch holds, as work: `ehash_tih` per unit, the TiH
/// its ehash stands for at the pool's published share scale (`null` while
/// the pool doesn't answer or the epoch has no fixed work per ehash), so the
/// operator sees how much of the epoch's unredeemed TiH the ehash covers.
async fn add_ehash_tih(sealed: &mut Value, main: Option<&str>) {
    let Some(pots) = sealed.as_object_mut() else {
        return;
    };
    let mint_of = |p: &Value, unit: &str| {
        p["pools"][unit]
            .as_str()
            .map(str::to_string)
            .or_else(|| main.map(str::to_string))
    };
    let mut mints: Vec<String> = Vec::new();
    for p in pots.values() {
        for unit in p["ehash"].as_object().into_iter().flat_map(|m| m.keys()) {
            if let Some(m) = mint_of(p, unit) {
                if !mints.contains(&m) {
                    mints.push(m);
                }
            }
        }
    }
    let mut scales: BTreeMap<String, Vec<hashu_mint::hashpool::Epoch>> = BTreeMap::new();
    for m in mints {
        let epochs = tokio::time::timeout(
            EHASH_EPOCHS_TIMEOUT,
            hashu_mint::hashpool::Client::new(&m).epochs(),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
        scales.insert(m, epochs);
    }
    for p in pots.values_mut() {
        let mut tih = serde_json::Map::new();
        for (unit, n) in p["ehash"].as_object().cloned().unwrap_or_default() {
            let rate = mint_of(p, &unit)
                .and_then(|m| scales.get(&m))
                .and_then(|es| es.iter().find(|e| e.unit == unit))
                .and_then(|e| hashu_mint::hashpool::tih_per_ehash(e.share_scale));
            let v = match (rate, n.as_u64()) {
                (Some(r), Some(n)) => json!(r.saturating_mul(n)),
                _ => Value::Null,
            };
            tih.insert(unit, v);
        }
        p["ehash_tih"] = Value::Object(tih);
    }
}

async fn expired_pool_json(s: &OperatorState) -> Value {
    let mut v = expired_pool_state(s);
    let main = v["running_mint"].as_str().map(str::to_string);
    add_ehash_tih(&mut v["sealed"], main.as_deref()).await;
    v
}

fn expired_pool_state(s: &OperatorState) -> Value {
    let set = s.controls.expired_pool();
    let pool = crate::expired::operator();
    let pots = crate::expired::pots();
    let clock = s.checkout.epochs.as_ref().and_then(|e| e.clock());
    let now_s = hashu_mint::capacity::now_ms() / 1000;
    json!({
        "available": crate::expired::available(),
        "on": pool.as_ref().is_some_and(|p| p.sealing()),
        "mint": set.as_ref().map(|(p, _)| &p.mint),
        "stratum": set.as_ref().map(|(p, _)| &p.stratum),
        "worker": set.as_ref().map(|(p, _)| &p.worker),
        "backups": set.as_ref().map(|(p, _)| p.backups.clone()).unwrap_or_default(),
        "max_backups": crate::expired::MAX_BACKUPS,
        "source": set.as_ref().map(|(_, src)| *src),
        "default_worker": hashu_mint::hashpool::DEFAULT_WORKER,
        // The pool the mine runs now (sealed epochs still mine there while
        // off), and its username there.
        "running_mint": pool.as_ref().map(|p| &p.config.mint_url),
        "user": pool.as_ref().map(|p| &p.user),
        "since_epoch": pots.as_ref().and_then(|p| p.since()),
        "current_epoch": clock.map(|c| c.current()),
        "ends_at": clock.map(|c| now_s + c.blocks_left() * hashu_core::epoch::TARGET_BLOCK_SECS),
        "sealed": pool.as_ref().map(|p| p.summary()["sealed"].clone()).unwrap_or_else(|| json!({})),
        "stalled": pool.as_ref().map(|p| p.summary()["stalled"].clone()).unwrap_or(Value::Null),
    })
}

/// `GET /api/reserve`: the ehash reserve's rule, as `GET /v1/hashu/reserve`
/// shows it, counted afresh.
async fn reserve(State(s): State<Arc<OperatorState>>) -> Response {
    Json(reserve_json(&s).await).into_response()
}

async fn reserve_json(s: &OperatorState) -> Value {
    let on = s.controls.ehash_reserve();
    if let Some(e) = &s.checkout.epochs {
        crate::reserve::refresh(e, &s.controls.capacity, on).await;
    }
    let mut v = crate::reserve::view(on);
    v["available"] = json!(crate::expired::available());
    v["pool_on"] = json!(crate::expired::operator().is_some_and(|p| p.sealing()));
    v["public"] = json!(s.controls.reserve_public());
    v
}

/// `POST /api/reserve` `{ "on"?: bool, "public"?: bool }`: turn the ehash
/// reserve on (it needs the expired-epoch pool on: the reserve is mined
/// there) or off, and publish its view or stop.
async fn set_reserve(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    let on = v.get("on").map(Value::as_bool);
    let public = v.get("public").map(Value::as_bool);
    let (Some(on), Some(public)) = (
        on.map_or(Some(None), |x| x.map(Some)),
        public.map_or(Some(None), |x| x.map(Some)),
    ) else {
        return bad("expected { \"on\"?: true | false, \"public\"?: true | false }".into());
    };
    if on.is_none() && public.is_none() {
        return bad("expected { \"on\"?: true | false, \"public\"?: true | false }".into());
    }
    if on == Some(true) && !crate::expired::available() {
        return bad("the ehash reserve needs epochs on (HASHU_EPOCHS=true)".into());
    }
    if on == Some(true) && !crate::expired::operator().is_some_and(|p| p.sealing()) {
        return bad(
            "turn on the pool for expired epochs first: the reserve is mined there and only its ehash counts"
                .into(),
        );
    }
    if let Some(on) = on {
        s.controls.set_ehash_reserve(on);
        tracing::info!(
            on,
            "operator turned the ehash reserve {}",
            if on { "on" } else { "off" }
        );
    }
    if let Some(p) = public {
        s.controls.set_reserve_public(p);
        tracing::info!(
            public = p,
            "operator {} the ehash reserve",
            if p { "published" } else { "stopped publishing" }
        );
    }
    Json(reserve_json(&s).await).into_response()
}

/// `GET /api/terms`: the seller and terms values, each with where it
/// comes from (`env`, `saved` or `unset`) and whether the served terms use
/// it.
async fn terms_setting(State(s): State<Arc<OperatorState>>) -> Response {
    Json(s.controls.terms.json()).into_response()
}

/// `POST /api/terms` `{ "set": { "SELLER_NAME": "…", "CONTACT": null } }`:
/// save values (null or blank goes back to the environment's). The page at
/// `/terms/` and the checkout's seller line change at once. All or
/// nothing: refused when the terms would use a blank value.
async fn set_terms_setting(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    let Some(set) = v.get("set").and_then(Value::as_object) else {
        return bad("expected { \"set\": { NAME: value or null } }".into());
    };
    let mut changes = BTreeMap::new();
    for (k, v) in set {
        match v {
            Value::Null => changes.insert(k.clone(), None),
            Value::String(t) => changes.insert(k.clone(), Some(t.clone())),
            _ => return bad(format!("{k} must be text or null")),
        };
    }
    if let Err(e) = s.controls.terms.set(&changes) {
        return bad(e);
    }
    s.controls.save();
    tracing::info!(names = ?changes.keys().collect::<Vec<_>>(), "operator changed the terms values");
    Json(s.controls.terms.json()).into_response()
}

/// `GET /api/rig-sessions`: how long ended rig sessions, with the IP
/// address each rig connected from, are kept in the ops database.
async fn rig_sessions_setting() -> Response {
    Json(rig_sessions_json()).into_response()
}

fn rig_sessions_json() -> Value {
    json!({
        "keep_days": crate::telemetry::session_keep_days(),
        "default_days": crate::telemetry::DEFAULT_SESSION_KEEP_DAYS,
        "min_days": crate::telemetry::SESSION_KEEP_DAYS_RANGE.start(),
        "max_days": crate::telemetry::SESSION_KEEP_DAYS_RANGE.end(),
    })
}

/// `POST /api/rig-sessions` `{ "keep_days": n }`: keep ended rig sessions
/// `n` days (1 to 3650). Saved with the operator settings; the next prune
/// applies it.
async fn set_rig_sessions_setting(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    let Some(days) = v.get("keep_days").and_then(Value::as_u64) else {
        return bad("expected { \"keep_days\": whole number of days }".into());
    };
    if let Err(e) = s.controls.set_rig_session_keep_days(days) {
        return bad(e);
    }
    tracing::info!(days, "operator set how long rig sessions are kept");
    Json(rig_sessions_json()).into_response()
}

/// `POST /api/expired-pool/release` `{ "epoch": n }`: release sealed epoch
/// `n`: claims open now on its ehash at full value, the rest is still mined
/// (see [`crate::expired::ExpiredPool::release`]).
async fn release_expired_epoch(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    let Some(epoch) = v["epoch"].as_u64() else {
        return bad("expected { \"epoch\": n }".into());
    };
    let Some(pool) = crate::expired::operator() else {
        return bad("no designated pool for expired epochs: nothing is sealed".into());
    };
    if let Err(e) = pool.release(epoch).await {
        return bad(e);
    }
    Json(expired_pool_json(&s).await).into_response()
}

/// `POST /api/expired-pool` `{ "on": true, "mint", "stratum", "worker"? }`
/// or `{ "on": false }`: turn the designated pool for expired epochs on
/// (checked first) or off. A field left out keeps what is set; off ignores
/// the pool fields and keeps the pool for turning it back on.
async fn set_expired_pool(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    let Some(on) = v["on"].as_bool() else {
        return bad(
            "expected { \"on\": true, \"mint\": url, \"stratum\": url } or { \"on\": false }"
                .into(),
        );
    };
    if !crate::expired::available() {
        return bad(
            "a designated pool for expired epochs needs epochs on (HASHU_EPOCHS=true)".into(),
        );
    }
    let prev = s.controls.expired_pool().map(|(p, _)| p);
    if !on {
        let Some(prev) = prev else {
            return Json(expired_pool_json(&s).await).into_response();
        };
        if let Err(e) = crate::expired::apply(None) {
            return bad(e);
        }
        s.controls
            .set_expired_pool(crate::operator::ExpiredPoolSetting { on: false, ..prev });
        tracing::info!("operator turned the designated pool for expired epochs off");
        return Json(expired_pool_json(&s).await).into_response();
    }
    let field = |k: &str, old: Option<&String>| -> String {
        v[k].as_str()
            .map(str::to_string)
            .or_else(|| old.cloned())
            .unwrap_or_default()
    };
    let backups = match v.get("backups") {
        None | Some(Value::Null) => prev.as_ref().map(|p| p.backups.clone()).unwrap_or_default(),
        Some(Value::Array(list)) => {
            let mut out = Vec::new();
            for b in list {
                match (b["mint"].as_str(), b["stratum"].as_str()) {
                    (Some(m), Some(st)) => out.push(crate::operator::ExpiredPoolBackup {
                        mint: m.into(),
                        stratum: st.into(),
                    }),
                    _ => return bad("each backup is { \"mint\": url, \"stratum\": url }".into()),
                }
            }
            out
        }
        Some(_) => return bad("backups must be a list of { \"mint\", \"stratum\" }".into()),
    };
    let set = crate::operator::ExpiredPoolSetting {
        on: true,
        mint: field("mint", prev.as_ref().map(|p| &p.mint)),
        stratum: field("stratum", prev.as_ref().map(|p| &p.stratum)),
        worker: field("worker", prev.as_ref().map(|p| &p.worker)),
        backups,
    };
    let cfg = match set.check() {
        Ok(c) => c,
        Err(e) => return bad(e),
    };
    // A pool the mine isn't on yet is asked first: it must answer as one.
    let running: Vec<String> = crate::expired::operator()
        .map(|p| p.pools().into_iter().map(|(m, _)| m).collect())
        .unwrap_or_default();
    let mints = std::iter::once(&cfg.mint_url).chain(cfg.backups.iter().map(|b| &b.mint_url));
    for m in mints {
        if !running.contains(m) {
            if let Err(e) = crate::ehash_swap::check_ehash_mint(m).await {
                return bad(e);
            }
        }
    }
    if let Err(e) = crate::expired::apply(Some(cfg.clone())) {
        return bad(e);
    }
    tracing::info!(mint = %cfg.mint_url, stratum = %cfg.stratum_url, worker = %cfg.worker, backups = cfg.backups.len(), "operator turned the designated pool for expired epochs on");
    s.controls
        .set_expired_pool(crate::operator::ExpiredPoolSetting::from_config(cfg, true));
    Json(expired_pool_json(&s).await).into_response()
}

/// `GET /api/sat-mints`: the sat mints whose ecash the mine takes as
/// payment, each with the sats the mine holds there (held payments and
/// unused fee reserves) and its last batch melt; mints the operator no
/// longer trusts are listed too while the mine holds sats there. Also the
/// batch melt threshold (`melt_at_sats`, null: every payment melts at
/// once).
async fn sat_mints(State(s): State<Arc<OperatorState>>) -> Response {
    Json(sat_mints_json(&s).await).into_response()
}

async fn sat_mints_json(s: &OperatorState) -> Value {
    let inbox = s.checkout.sat_inbox.as_deref();
    let held = match inbox {
        Some(i) => i.held().await.unwrap_or_default(),
        None => Default::default(),
    };
    let held_at = |url: &str| {
        held.iter()
            .find(|(m, _)| normalize_mint_url(m).is_ok_and(|m| m == url))
            .map(|(_, v)| *v)
    };
    let mut mints = Vec::new();
    let trusted = s.controls.trusted_sat_mints();
    for url in &trusted {
        mints.push(json!({
            "url": url,
            "trusted": true,
            "balance_sats": inbox.map(|_| held_at(url).unwrap_or(0)),
            "last_melt": inbox.and_then(|i| i.last_melt(url)),
        }));
    }
    for (url, sats) in &held {
        let norm = normalize_mint_url(url).unwrap_or_else(|_| url.clone());
        if trusted.contains(&norm) {
            continue;
        }
        mints.push(json!({
            "url": norm,
            "trusted": false,
            "balance_sats": sats,
            "last_melt": inbox.and_then(|i| i.last_melt(&norm)),
        }));
    }
    json!({
        "mints": mints,
        "max": MAX_TRUSTED_SAT_MINTS,
        "melt_at_sats": s.controls.sat_melt_at_sats(),
        "max_melt_at_sats": MAX_SAT_MELT_AT_SATS,
    })
}

/// `POST /api/sat-mints` `{ "add": url }` or `{ "remove": url }`: trust a
/// sat mint's ecash as payment, or stop. A mint is checked before it is
/// added: it must answer and pay Lightning invoices with sats.
/// `{ "melt_at_sats": n | null }` sets or clears the batch melt threshold;
/// `{ "melt": url }` melts what the mine holds there now.
async fn set_sat_mints(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    if let Some(url) = v["remove"].as_str() {
        if s.controls.remove_trusted_sat_mint(url) {
            tracing::info!(mint = url, "operator stopped trusting a sat mint");
        }
    } else if let Some(url) = v["add"].as_str() {
        let url = match normalize_mint_url(url) {
            Ok(u) => u,
            Err(e) => return bad(e),
        };
        let own = [&s.checkout.public_url, &s.checkout.internal_url];
        if own
            .iter()
            .any(|o| normalize_mint_url(o).is_ok_and(|o| o == url))
        {
            return bad("that is this mine: it takes its own TiH already".into());
        }
        if let Err(e) = crate::sat_mints::check_sat_mint(&url).await {
            return bad(e);
        }
        if let Err(e) = s.controls.add_trusted_sat_mint(&url) {
            return bad(e);
        }
        tracing::info!(mint = %url, "operator trusted a sat mint");
    } else if let Some(t) = v.get("melt_at_sats") {
        let at = match t {
            Value::Null => None,
            t => match t.as_u64() {
                Some(n) => Some(n),
                None => return bad("melt_at_sats must be a whole number of sats, or null".into()),
            },
        };
        if let Err(e) = s.controls.set_sat_melt_at_sats(at) {
            return bad(e);
        }
        tracing::info!(melt_at_sats = ?at, "operator set the sat batch melt threshold");
    } else if let Some(url) = v["melt"].as_str() {
        let Some(inbox) = &s.checkout.sat_inbox else {
            return bad("this mine holds no sats".into());
        };
        let url = match normalize_mint_url(url) {
            Ok(u) => u,
            Err(e) => return bad(e),
        };
        // The inbox names mints as the wallets do; melt under that name.
        let name = inbox
            .held()
            .await
            .unwrap_or_default()
            .into_keys()
            .find(|m| normalize_mint_url(m).is_ok_and(|m| m == url))
            .unwrap_or(url.clone());
        if let Err(e) = inbox.melt_to_node(&name).await {
            return (StatusCode::BAD_GATEWAY, Json(json!({ "error": e }))).into_response();
        }
    } else {
        return bad(
            "send { \"add\": url }, { \"remove\": url }, { \"melt\": url } or { \"melt_at_sats\": n }"
                .into(),
        );
    }
    Json(sat_mints_json(&s).await).into_response()
}

/// `GET /api/ehash-mints`: the ehash pools whose ehash the mine swaps for
/// TiH, each with the ehash the mine holds there (per day, with where the
/// day stands at the pool), the msat it converted to, and the TiH issued.
async fn ehash_mints(State(s): State<Arc<OperatorState>>) -> Response {
    Json(ehash_mints_json(&s).await).into_response()
}

/// How long the pool gets to list its days for the operator's view.
const EHASH_EPOCHS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

async fn ehash_mints_json(s: &OperatorState) -> Value {
    let inbox = s.checkout.ehash_inbox.as_deref();
    let mut mints = Vec::new();
    // On first, then switched off, then any other pool the mine still
    // holds ehash from.
    let on = s.controls.trusted_ehash_mints();
    let mut listed: Vec<(String, bool)> = on.iter().map(|u| (u.clone(), true)).collect();
    let extra = s
        .controls
        .ehash_mints_off()
        .into_iter()
        .chain(inbox.map(|i| i.mints()).unwrap_or_default());
    for u in extra {
        if !listed.iter().any(|(l, _)| *l == u) {
            listed.push((u, false));
        }
    }
    for (url, accepting) in listed {
        let held = inbox.map(|i| i.summary(&url));
        let units = inbox.map(|i| i.held(&url)).unwrap_or_default();
        let converting = inbox.map(|i| i.converting()).unwrap_or_default();
        // Where each held day stands, if the pool answers in time.
        let epochs = if units.is_empty() {
            Vec::new()
        } else {
            tokio::time::timeout(
                EHASH_EPOCHS_TIMEOUT,
                hashu_mint::hashpool::Client::new(&url).epochs(),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
        };
        let days: Vec<Value> = units
            .iter()
            .map(|(unit, ehash)| {
                let e = epochs.iter().find(|e| &e.unit == unit);
                json!({
                    "unit": unit,
                    "ehash": ehash,
                    "number": e.and_then(|e| e.number),
                    "stage": e.map(|e| e.stage()),
                    "share_scale": e.and_then(|e| e.share_scale),
                    "msat_due": e
                        .filter(|e| e.stage() == "paid")
                        .map(|e| hashu_mint::hashpool::payout_msat(e, *ehash)),
                    // A conversion whose answer was lost: Convert fetches it.
                    "converting": converting.contains_key(&format!("{url} {unit}")),
                })
            })
            .collect();
        let msat = match &s.checkout.sat_inbox {
            Some(w) => w.balance_in(&url, cdk::nuts::CurrencyUnit::Msat).await.ok(),
            None => None,
        };
        // The key Hashpool redemptions are mined to here (crate::sweep).
        let sweep_key = crate::sweep::installed().and_then(|w| w.pubkey_at(&url));
        mints.push(json!({
            "url": url, "accepting": accepting, "held": held, "days": days, "msat": msat,
            "sweep_key": sweep_key,
        }));
    }
    let actions: Vec<Value> = inbox
        .map(|i| i.actions())
        .unwrap_or_default()
        .into_iter()
        .rev()
        .take(20)
        .map(|a| {
            json!({
                "at_ms": a.at_ms, "mint": a.mint, "unit": a.unit, "kind": a.kind,
                "ehash": a.ehash, "msat": a.msat, "token": a.token,
            })
        })
        .collect();
    json!({
        "mints": mints,
        "max": MAX_TRUSTED_EHASH_MINTS,
        // False when the mine keeps no ehash store (no data dir).
        "enabled": inbox.is_some(),
        "actions": actions,
    })
}

/// `POST /api/ehash-mints`, one of:
/// - `{ "add": url }` / `{ "remove": url }`: swap a pool's ehash for TiH
///   (switch it on), or stop (switch it off: it stays listed with the
///   ehash the mine holds there). A pool is checked before it is switched
///   on: it must publish its ehash epochs (`GET /v1/ehash/epochs`).
/// - `{ "forget": url }`: drop a pool from the list (ehash the mine still
///   holds there keeps it listed, switched off).
/// - `{ "withdraw": { mint, unit } }`: hand that day's held ehash to the
///   operator as a token (answer `token`).
/// - `{ "convert": { mint, unit } }`: swap a paid day's held ehash for msat
///   at the pool, kept in the mine's msat wallet there.
/// - `{ "pay": { mint, invoice } }`: pay a Lightning invoice from that msat.
///
/// Answers the list as `GET` does, plus `done` for an action.
async fn set_ehash_mints(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    let mut done = Value::Null;
    if let Some(url) = v["remove"].as_str() {
        if s.controls.remove_trusted_ehash_mint(url) {
            tracing::info!(mint = url, "operator stopped taking ehash from a pool");
        }
    } else if let Some(url) = v["forget"].as_str() {
        if s.controls.forget_ehash_mint(url) {
            tracing::info!(mint = url, "operator dropped an ehash pool from the list");
        }
    } else if let Some(url) = v["add"].as_str() {
        let url = match normalize_mint_url(url) {
            Ok(u) => u,
            Err(e) => return bad(e),
        };
        let own = [&s.checkout.public_url, &s.checkout.internal_url];
        if own
            .iter()
            .any(|o| normalize_mint_url(o).is_ok_and(|o| o == url))
        {
            return bad("that is this mine, not an ehash pool".into());
        }
        if let Err(e) = crate::ehash_swap::check_ehash_mint(&url).await {
            return bad(e);
        }
        if let Err(e) = s.controls.add_trusted_ehash_mint(&url) {
            return bad(e);
        }
        tracing::info!(mint = %url, "operator takes ehash from a pool");
    } else if let Some((kind, a)) = ["withdraw", "convert", "pay"]
        .iter()
        .find_map(|k| v[*k].as_object().map(|a| (*k, a)))
    {
        let Some(inbox) = s.checkout.ehash_inbox.as_deref() else {
            return bad("this mine keeps no ehash".into());
        };
        // Held ehash may be from a pool the operator since removed.
        let Ok(mint) =
            normalize_mint_url(a.get("mint").and_then(Value::as_str).unwrap_or_default())
        else {
            return bad("mint must be the pool's URL".into());
        };
        let unit = a.get("unit").and_then(Value::as_str).unwrap_or_default();
        let result = match kind {
            "withdraw" => inbox
                .withdraw(&mint, unit)
                .await
                .map(|(token, ehash)| json!({ "token": token, "ehash": ehash })),
            "convert" => match &s.checkout.sat_inbox {
                Some(w) => inbox
                    .convert(&mint, unit, w)
                    .await
                    .map(|(ehash, msat)| json!({ "ehash": ehash, "msat": msat })),
                None => Err("this mine keeps no msat wallet".into()),
            },
            _ => {
                let invoice = a
                    .get("invoice")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                match (&s.checkout.sat_inbox, invoice.is_empty()) {
                    (_, true) => Err("invoice must be a Lightning invoice".into()),
                    (None, _) => Err("this mine keeps no msat wallet".into()),
                    (Some(w), false) => w
                        .pay_from(&mint, cdk::nuts::CurrencyUnit::Msat, invoice)
                        .await
                        .map(|(msat, fee)| {
                            tracing::info!(mint = %mint, msat, fee, "operator paid an invoice from converted ehash");
                            json!({ "msat": msat, "fee_msat": fee })
                        })
                        .map_err(|e| e.to_string()),
                }
            }
        };
        match result {
            Ok(d) => done = d,
            Err(e) => return bad(e),
        }
    } else {
        return bad(
            "send { \"add\": url }, { \"remove\": url }, { \"forget\": url }, or { \"withdraw\" | \"convert\": { mint, unit } }, { \"pay\": { mint, invoice } }".into(),
        );
    }
    let mut out = ehash_mints_json(&s).await;
    out["done"] = done;
    Json(out).into_response()
}

/// `POST /api/test-mint` `{ "amount_tih": n }`: mint TiH without payment
/// and return the token. Operator-only, like everything on this port.
async fn test_mint(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let Some(amount) = v["amount_tih"]
        .as_u64()
        .filter(|a| (1..=MAX_TEST_MINT_TIH).contains(a))
    else {
        return bad(format!("amount_tih must be 1 to {MAX_TEST_MINT_TIH}"));
    };
    match checkout::operator_test_mint(&s.checkout, &s.mint, amount, "Hashu test TiH (operator)")
        .await
    {
        Ok((token, quote)) => {
            let token_qr = crate::checkout::token_qr_frames(&token);
            Json(json!({ "token": token, "token_qr": token_qr, "amount_tih": amount, "quote": quote }))
                .into_response()
        }
        Err((code, msg)) => (code, Json(json!({ "error": msg }))).into_response(),
    }
}

/// `POST /api/inbox/send-hashes` `{ peer, amount_tih, note?, epoch? }`: mint hashes
/// like the test mint and send them to `peer` as a token in a direct
/// message. The token is in the answer either way.
async fn send_hashes(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let Some(rel) = s.reliability.clone() else {
        return bad("direct messages are off".into());
    };
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let peer = v["peer"].as_str().unwrap_or_default().trim().to_string();
    if hashu_mint::inbox::parse_peer(&peer).is_err() {
        return bad("peer must be an npub or a hex public key".into());
    }
    let Some(amount) = v["amount_tih"]
        .as_u64()
        .filter(|a| (1..=MAX_TEST_MINT_TIH).contains(a))
    else {
        return bad(format!("amount_tih must be 1 to {MAX_TEST_MINT_TIH}"));
    };
    let note = v["note"].as_str().unwrap_or_default().trim();
    if note.chars().count() > 1000 {
        return bad("note longer than 1000 characters".into());
    }
    let future = match future_epoch(&s, &v["epoch"]) {
        Ok(f) => f,
        Err(e) => return bad(e),
    };
    // Relays are checked before minting, so nothing is minted to go nowhere.
    if rel.configured_relays().is_empty() {
        return bad("no Nostr relays configured (HASHU_NOSTR_RELAYS)".into());
    }
    let minted = match &future {
        Some((epochs, e)) => {
            checkout::operator_mint_future_proofs(&s.checkout, &s.mint, epochs, *e, amount).await
        }
        None => checkout::operator_mint_proofs(&s.checkout, &s.mint, amount).await,
    };
    let (proofs, quote) = match minted {
        Ok(x) => x,
        Err((code, msg)) => return (code, Json(json!({ "error": msg }))).into_response(),
    };
    let epoch = future.as_ref().map(|(_, e)| *e);
    let memo = hashes_memo(note, amount, &s.checkout.public_url, epoch);
    // The token too: shown if the message cannot be sent.
    let token = match cdk::mint_url::MintUrl::from_str(&s.checkout.public_url) {
        Ok(u) => cdk::nuts::Token::new(
            u,
            proofs.clone(),
            Some(memo.clone()),
            cdk::nuts::CurrencyUnit::Custom("tih".into()),
        )
        .to_string(),
        Err(e) => return bad(e.to_string()),
    };
    let text = hashes_payload(&s.checkout.public_url, &memo, &proofs);
    match rel.send_reply(OPERATOR_MINT, &peer, &text).await {
        Ok(m) => Json(json!({
            "message": m,
            "token": token,
            "amount_tih": amount,
            "epoch": epoch,
            "quote": quote,
        }))
        .into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": format!("minted, but the message was not sent: {e}. The token is below: send it another way or redeem it."),
                "token": token,
                "amount_tih": amount,
                "epoch": epoch,
            })),
        )
            .into_response(),
    }
}

/// The future epoch `epoch` (a send-hashes field) asks for, with the
/// mine's epochs: `None` for the current epoch (absent, null or the
/// current number), which sells as before.
#[allow(clippy::type_complexity)]
fn future_epoch(
    s: &OperatorState,
    epoch: &Value,
) -> Result<Option<(Arc<hashu_mint::epoch::Epochs>, u64)>, String> {
    if epoch.is_null() {
        return Ok(None);
    }
    let e = epoch
        .as_u64()
        .ok_or("epoch must be a whole number, or left out for the current one")?;
    let epochs = s
        .checkout
        .epochs
        .clone()
        .ok_or("this mine doesn't date hashes to epochs (HASHU_EPOCHS=true turns it on)")?;
    let current = epochs
        .clock()
        .ok_or("the epoch clock has not read the chain yet")?
        .current();
    match e.cmp(&current) {
        std::cmp::Ordering::Less => Err(format!("epoch {e} has ended")),
        std::cmp::Ordering::Equal => Ok(None),
        std::cmp::Ordering::Greater => Ok(Some((epochs, e))),
    }
}

/// The note sent with hashes: the operator's, or one naming the amount
/// (and the epoch, for hashes dated to one that hasn't started).
fn hashes_memo(note: &str, amount_tih: u64, mint_url: &str, epoch: Option<u64>) -> String {
    if !note.is_empty() {
        return note.to_string();
    }
    let base = format!("{} of hashes from {mint_url}", fmt_hashes(amount_tih));
    match epoch {
        Some(e) => format!(
            "{base}, dated to epoch {e} (from block {})",
            fmt_thousands(hashu_core::epoch::start_height(e))
        ),
        None => base,
    }
}

/// A hashes DM: a NUT-18 payment payload (`{mint, unit, memo, proofs}`) as
/// the message content, which Cashu wallets that take payments over NIP-17
/// (Cashu.me and its forks, hashu.me) receive as an incoming payment.
fn hashes_payload(mint_url: &str, memo: &str, proofs: &cdk::nuts::Proofs) -> String {
    json!({
        "mint": mint_url,
        "unit": "tih",
        "memo": memo,
        "proofs": proofs,
    })
    .to_string()
}

/// `4 EiH (4,194,304 TiH)`, `1.5 PiH (1,536 TiH)`, `12 TiH`.
fn fmt_hashes(tih: u64) -> String {
    let (unit, f) = if tih >= 1 << 20 {
        ("EiH", (1u64 << 20) as f64)
    } else if tih >= 1 << 10 {
        ("PiH", 1024.0)
    } else {
        return format!("{tih} TiH");
    };
    let v = format!("{:.2}", tih as f64 / f);
    let v = v.trim_end_matches('0').trim_end_matches('.');
    format!("{v} {unit} ({} TiH)", fmt_thousands(tih))
}

fn fmt_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `POST /api/test-redeem` `{ token, pool_url, worker_name }`: same as the
/// checkout's redeem, from the operator page.
async fn test_redeem(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    checkout::redeem(State(s.checkout.clone()), body).await
}

async fn capacity(State(s): State<Arc<OperatorState>>) -> Json<Value> {
    Json(json!(s.controls.capacity.snapshot(now_ms())))
}

async fn set_capacity(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    let now = now_ms();
    if let Some(list) = v.get("rentals").filter(|x| !x.is_null()) {
        let Some(list) = list.as_array() else {
            return bad("rentals must be a list".into());
        };
        let rentals = match list.iter().map(|r| rental_from_json(r, now)).collect() {
            Ok(r) => r,
            Err(e) => return bad(e),
        };
        s.controls.capacity.set_manual(rentals);
    }
    if let Some(l) = v.get("limit") {
        let limit = match l {
            Value::Null => None,
            Value::Bool(b) => Some(*b),
            _ => return bad("limit must be true, false or null".into()),
        };
        s.controls.capacity.set_limit(limit);
    }
    if let Some(h) = v.get("live_horizon_hours") {
        let hours = match h {
            Value::Null => None,
            Value::Number(n) => n.as_f64(),
            _ => return bad("live_horizon_hours must be a number of hours or null".into()),
        };
        if let Err(e) = s.controls.capacity.set_live_horizon(hours) {
            return bad(e);
        }
    }
    // Owed may have moved since the last refresh; recount before answering
    // (this also stocks a first live batch for a newly set horizon).
    if let Ok(o) = obligations(&s.mint, &s.control.ledger).await {
        s.controls.capacity.set_owed(o.total_owed(), now_ms());
        s.controls.capacity.set_sold(o.stock_sold as f64);
        s.controls.capacity.refresh_live(now_ms());
    }
    if v.get("restock_live").and_then(Value::as_bool) == Some(true) {
        if let Err(e) = s.controls.capacity.restock_live(now_ms()) {
            return bad(e);
        }
    }
    let snap = s.controls.capacity.snapshot(now_ms());
    tracing::info!(
        rented_ths = snap.rented_ths,
        live_horizon_hours = ?snap.live.horizon_hours,
        capacity_tih = snap.capacity_tih,
        available_tih = ?snap.available_tih,
        "operator changed capacity"
    );
    Json(json!(snap)).into_response()
}

/// `?reveal=1` adds the rentals' pool password (the operator's "show").
async fn autorent_status(
    State(s): State<Arc<OperatorState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let reveal = q.get("reveal").is_some_and(|v| v == "1");
    match &s.autorent {
        Some(a) => Json(a.status_with(now_ms(), reveal)).into_response(),
        None => (StatusCode::NOT_FOUND, "automatic renting is not set up").into_response(),
    }
}

/// `{ "rent": "<proposal>" }` rents that proposal now (the operator's OK);
/// anything else is settings to change, e.g. `{ "auto": true }`.
async fn set_autorent(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    let Some(a) = &s.autorent else {
        return (StatusCode::NOT_FOUND, "automatic renting is not set up").into_response();
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    if let Some(w) = v.get("rent") {
        let Some(w) = w.as_str() else {
            return bad("rent must be a proposal's name".into());
        };
        return match a.rent(w, crate::autorent::Placed::Manual).await {
            Ok(st) => Json(st).into_response(),
            Err(e) => (StatusCode::CONFLICT, e).into_response(),
        };
    }
    match a.set(&v) {
        Ok(st) => {
            tracing::info!(settings = %st["settings"], "operator changed automatic renting");
            Json(st).into_response()
        }
        Err(e) => bad(e),
    }
}

async fn mrr_status(State(s): State<Arc<OperatorState>>) -> Json<Value> {
    Json(json!(s.mrr.status()))
}

/// `{ "key", "secret", "rental_ids"? }` connects (checked against the MRR
/// API first), `{ "rental_ids" }` alone changes the filter on the running
/// key, `{ "disconnect": true }` stops syncing.
async fn set_mrr(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    use crate::mrr_sync::MrrCredentials;
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    if v.get("disconnect").and_then(Value::as_bool) == Some(true) {
        if let Err(e) = s.mrr.set(None) {
            return server_error(e.to_string());
        }
        tracing::info!("operator disconnected MRR");
        return Json(json!(s.mrr.status())).into_response();
    }
    let ids: Option<Vec<String>> = match v.get("rental_ids") {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) => Some(t.split(',').map(str::to_string).collect()),
        Some(Value::Array(a)) => {
            let mut out = Vec::new();
            for x in a {
                match x {
                    Value::String(t) => out.push(t.clone()),
                    Value::Number(n) => out.push(n.to_string()),
                    _ => return bad("rental_ids must be ids".into()),
                }
            }
            Some(out)
        }
        _ => return bad("rental_ids must be a list or a comma-separated string".into()),
    };
    let text = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let (key, secret) = (text("key"), text("secret"));
    let creds = if key.is_empty() && secret.is_empty() {
        // Only the rental filter changes; keep the running key.
        let Some(cur) = s.mrr.current() else {
            return bad("enter the MRR API key and secret".into());
        };
        let Some(ids) = ids else {
            return bad("nothing to change".into());
        };
        match MrrCredentials::new(&cur.key, &cur.secret, &ids) {
            Some(c) => c,
            None => return bad("enter the MRR API key and secret".into()),
        }
    } else {
        let Some(c) = MrrCredentials::new(&key, &secret, &ids.unwrap_or_default()) else {
            return bad("enter both the MRR API key and secret".into());
        };
        // Check them before they replace working ones.
        if let Err(e) = s.mrr.account(&c).active_rentals().await {
            return bad(format!("MRR rejected these credentials: {e}"));
        }
        c
    };
    if let Err(e) = s.mrr.set(Some(creds)) {
        return server_error(e.to_string());
    }
    let st = s.mrr.status();
    tracing::info!(key = ?st.key_hint, rental_ids = ?st.rental_ids, "operator set MRR credentials");
    Json(json!(st)).into_response()
}

/// `POST /api/mrr/name-workers`: give each followed rental sharing a
/// worker on this mine a spell name of its own (see [`crate::mrr_sync::MrrSync::name_workers`]),
/// so the hashrate chart can tell the rentals apart. Changes the rentals on
/// MRR; the operator presses it.
async fn name_mrr_workers(State(s): State<Arc<OperatorState>>) -> Response {
    let host = s.info.stratum.as_ref().map(|a| a.host.clone());
    // Stratum users seen here in the last hour: a pool with one of these
    // workers is this mine's, whatever host the rental names.
    let users: std::collections::HashSet<String> = match &s.control.router {
        Some(r) => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default();
            r.rig_sessions(now.saturating_sub(3_600_000))
                .0
                .into_iter()
                .map(|x| x.rig)
                .collect()
        }
        None => Default::default(),
    };
    match s
        .mrr
        .name_workers(host.as_deref(), &users, crate::rig_names::pick)
        .await
    {
        Ok(named) => Json(json!({ "rentals": named, "mrr": s.mrr.status() })).into_response(),
        Err(e) => bad(e),
    }
}

async fn nicehash_status(State(s): State<Arc<OperatorState>>) -> Json<Value> {
    Json(json!(s.nicehash.status()))
}

/// `{ "key", "secret", "org_id" }` saves (checked with NiceHash first),
/// `{ "check": true }` reads the balance again, `{ "clear": true }`
/// forgets the key.
async fn set_nicehash(State(s): State<Arc<OperatorState>>, body: Bytes) -> Response {
    use crate::nicehash_settings::NiceHashCredentials;
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return bad(format!("invalid JSON: {e}")),
    };
    let flag = |k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
    if flag("clear") {
        return match s.nicehash.clear() {
            Ok(st) => Json(json!(st)).into_response(),
            Err(e) => server_error(e.to_string()),
        };
    }
    if flag("check") {
        return match s.nicehash.check().await {
            Ok(st) => Json(json!(st)).into_response(),
            Err(e) => bad(e),
        };
    }
    let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
    let Some(creds) = NiceHashCredentials::new(text("key"), text("secret"), text("org_id")) else {
        return bad("enter the NiceHash API key, secret and organization id".into());
    };
    match s.nicehash.connect(creds).await {
        Ok(st) => Json(json!(st)).into_response(),
        Err(e) => bad(e),
    }
}

fn server_error(msg: String) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": msg })),
    )
        .into_response()
}

/// `GET /api/plan`: the hashrate planner (404 with epochs off).
async fn plan_status(State(s): State<Arc<OperatorState>>) -> Response {
    match &s.planner {
        Some(p) => crate::planner::get_plan(State(p.clone())).await,
        None => no_planner(),
    }
}

/// `POST /api/plan` `{"epochs": {"<epoch>": <TH/s> | null}}`.
async fn set_plan(State(s): State<Arc<OperatorState>>, body: String) -> Response {
    match &s.planner {
        Some(p) => crate::planner::post_plan(State(p.clone()), body).await,
        None => no_planner(),
    }
}

fn no_planner() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "the hashrate planner needs epochs on (HASHU_EPOCHS=true)" })),
    )
        .into_response()
}

fn bad(msg: String) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
}

fn controls_json(s: &OperatorState) -> Value {
    json!({
        "issuance_paused": s.controls.issuance_paused(),
        "markup_bps": s.controls.markup_bps(),
        "heat_j_per_th": s.controls.heat_j_per_th(),
        "price_source": s.controls.price_mode().as_str(),
        "fixed_msat_per_pih": s.controls.fixed_msat_per_pih(),
        "market": s.controls.market_name(),
        "market_msat_per_pih": s.controls.market_msat_per_pih(),
        "rental_msat_per_pih": s.controls.rental_msat_per_pih(),
        // The planner's price for a 1,000 PiH purchase redeemed at once
        // (the size the headline price is quoted at).
        "planned_msat_per_pih": s.controls.planned_msat_per_pih(1_000.0 * TIH_PER_PIH as f64),
        "trusted_sat_mints": s.controls.trusted_sat_mints(),
        "trusted_ehash_mints": s.controls.trusted_ehash_mints(),
        "epoch_end_pause_hours": s.controls.epoch_end_pause_hours(),
        "current_epoch_closed": s.controls.current_epoch_closed(),
        "epochs_on": s.controls.epochs_on(),
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

async fn operator(State(s): State<Arc<OperatorState>>) -> Response {
    match operator_json(&s).await {
        Ok(mut v) => {
            // Whether the page shows "Log out".
            v["login"] = json!(s.auth.login_enabled());
            v["build"] = hashu_core::build::json();
            Json(v).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// TiH the mint owes: ecash out, paid-but-unminted quotes, and the
/// undelivered rest of open redemptions.
#[derive(Debug, Default)]
pub struct Obligations {
    pub signed: u64,
    pub spent: u64,
    pub melting: u64,
    pub in_circulation: u64,
    pub sold: BTreeMap<String, u64>,
    pub paid_not_minted: u64,
    pub quotes_open: u64,
    /// TiH minted by the operator's test mint, all time.
    pub test_minted: u64,
    pub open_count: u64,
    pub open_remaining_tih: f64,
    /// Running total a stock is drawn down by (#92): TiH paid for (or
    /// issued) over every quote, plus open quotes that have not expired,
    /// which reserve stock until they do.
    pub stock_sold: u64,
}

impl Obligations {
    pub fn total_owed(&self) -> f64 {
        self.in_circulation as f64 + self.paid_not_minted as f64 + self.open_remaining_tih
    }
}

pub async fn obligations(mint: &Mint, ledger: &RedemptionLedger) -> anyhow::Result<Obligations> {
    let epochs = crate::epochs::operator();
    obligations_for(mint, ledger, None, epochs.as_deref()).await
}

/// [`obligations`] of supplier `supplier`'s mint (`None`: the operator's),
/// counting only that mint's redemptions in the shared ledger. `epochs`:
/// that mint's epochs, when on (#126).
pub async fn obligations_for(
    mint: &Mint,
    ledger: &RedemptionLedger,
    supplier: Option<&str>,
    epochs: Option<&hashu_mint::epoch::Epochs>,
) -> anyhow::Result<Obligations> {
    // keyset_amounts counts every signature and every spent proof, swaps
    // included; swaps add equally to both, so the difference is the TiH
    // ecash still in holders' hands.
    let tih_keysets: Vec<_> = mint
        .keysets()
        .keysets
        .into_iter()
        .filter(|k| k.unit == tih_unit())
        .map(|k| k.id)
        .collect();
    let issued = mint.total_issued().await?;
    let redeemed = mint.total_redeemed().await?;
    let sum = |m: &std::collections::HashMap<_, cdk::Amount>| -> u64 {
        tih_keysets
            .iter()
            .filter_map(|id| m.get(id))
            .map(|a| u64::from(*a))
            .sum()
    };
    let (signed, spent) = (sum(&issued), sum(&redeemed));
    // A hashrate melt stays pending until its redemption is filled, and its
    // inputs only count as spent then. Those TiH are owed as an open
    // redemption, so take them out of circulation to avoid counting twice.
    // The inputs cover the quote amount (the redemption's floor) plus the
    // fee reserve (the refundable rest), so take out both: the amount alone
    // left all but the floor counted twice while a redemption was open.
    let melting: u64 = mint
        .melt_quotes()
        .await?
        .iter()
        .filter(|q| q.unit == tih_unit() && q.state == cdk::nuts::MeltQuoteState::Pending)
        .map(|q| q.amount().value() + q.fee_reserve().value())
        .sum();
    // With epochs on (#126), conversions are signed outside cdk: cdk sees
    // their vouchers spent but never signed, so add them back.
    let outside = epochs.map(crate::epochs::outside_cdk).unwrap_or(0);
    // Sealed epochs' unspent TiH are owed as the designated pool's work
    // (#228, operator's mine only), not as vouchers.
    let sealed = if supplier.is_none() {
        crate::expired::sealed_unclaimed_tih()
    } else {
        0
    };
    let in_circulation = (signed + outside)
        .saturating_sub(spent)
        .saturating_sub(melting)
        .saturating_sub(sealed);

    // TiH sold over each rail, from the mint quotes.
    let mut sold: BTreeMap<String, u64> = BTreeMap::new();
    let mut paid_not_minted = 0u64;
    let mut quotes_open = 0u64;
    let mut test_minted = 0u64;
    let mut stock_sold = 0u64;
    let now_s = now_ms() / 1000;
    for q in mint.mint_quotes().await? {
        if q.unit != tih_unit() {
            continue;
        }
        // Future-epoch purchases are owed in their epoch, not now (#126).
        if epochs.is_some_and(|e| e.purchase(&q.id.to_string()).is_some()) {
            continue;
        }
        let issued = q.amount_issued().value();
        let paid = q.amount_paid().value();
        stock_sold += if paid.max(issued) > 0 {
            paid.max(issued)
        } else if q.expiry > now_s {
            q.amount.as_ref().map(|a| a.value()).unwrap_or(0)
        } else {
            0
        };
        // Operator test mints are marked paid with an `operator-test-` id.
        if q.payments
            .iter()
            .any(|p| p.payment_id.starts_with("operator-test-"))
        {
            test_minted += issued;
            paid_not_minted += paid.saturating_sub(issued);
            continue;
        }
        *sold.entry(q.payment_method.to_string()).or_default() += issued;
        paid_not_minted += paid.saturating_sub(issued);
        if paid == 0 {
            quotes_open += 1;
        }
    }

    let mut open_count = 0;
    let mut open_remaining_tih = 0.0;
    // Each mint owes only its own redemptions.
    // The mine's own redemptions into the ehash reserve (#257) owe no one.
    let reserve = supplier
        .is_none()
        .then(crate::expired::reserve_pots)
        .flatten();
    for r in ledger
        .all()
        .into_iter()
        .filter(|r| r.supplier.as_deref() == supplier)
        .filter(|r| {
            !reserve
                .as_ref()
                .is_some_and(|p| p.is_reserve_tranche(&r.id.to_string()))
        })
    {
        if !r.state.is_finished() {
            let filled = r.accumulated_hashes as f64 / HASHES_PER_TIH as f64;
            open_remaining_tih += (r.amount_tih as f64 - filled).max(0.0);
            open_count += 1;
        }
    }
    Ok(Obligations {
        signed,
        spent,
        melting,
        in_circulation,
        sold,
        paid_not_minted,
        quotes_open,
        test_minted,
        open_count,
        open_remaining_tih,
        stock_sold,
    })
}

/// What the supply rows need from the obligations and the ledger.
pub fn supply_counts(o: &Obligations, ledger: &RedemptionLedger) -> crate::supply::Counts {
    let delivered: f64 = ledger
        .all()
        .iter()
        .filter(|r| r.supplier.is_none())
        .map(|r| (r.accumulated_hashes as f64 / HASHES_PER_TIH as f64).min(r.amount_tih as f64))
        .sum();
    crate::supply::Counts {
        redeeming_tih: o.open_remaining_tih,
        open_redemptions: o.open_count,
        sold_total_tih: o.sold.values().sum::<u64>() as f64,
        delivered_total_tih: delivered,
    }
}

/// `GET /api/supply`: the dashboard's supply charts. Rows are unfiltered
/// (redeeming split out at any count, delivered every hour) and a live
/// row for right now is added; future epochs on sale come from the epoch
/// plan, mined work from the reliability record.
/// Most sales `/api/sales` lists.
pub const SALES_LISTED: usize = 200;

/// The operator's sales, newest first (at most [`SALES_LISTED`]), with
/// the last 24 h's totals and what the running rentals cost per day.
async fn sales_status(State(s): State<Arc<OperatorState>>) -> Response {
    let quotes = match s.mint.mint_quotes().await {
        Ok(q) => q,
        Err(e) => return bad(e.to_string()),
    };
    let epochs = crate::epochs::operator();
    let list = crate::sales::sales(&quotes, |id| {
        epochs
            .as_ref()
            .and_then(|e| e.purchase(id))
            .map(|p| p.dated.epoch)
    });
    let now = now_ms();
    let day = crate::sales::totals_since(&list, (now / 1000).saturating_sub(86_400));
    let all = crate::sales::totals_since(&list, 0);
    Json(json!({
        "now_ms": now,
        "count": list.len(),
        "first_s": list.last().map(|x| x.time_s),
        "all": all,
        "day": day,
        "rentals": s.controls.capacity.rental_spend(now),
        "sales": &list[..list.len().min(SALES_LISTED)],
    }))
    .into_response()
}

async fn supply_status(State(s): State<Arc<OperatorState>>) -> Response {
    let Some(h) = s.supply.clone() else {
        return bad("supply history is off".into());
    };
    let now = now_ms();
    let live = match obligations(&s.mint, &s.control.ledger).await {
        Ok(o) => crate::supply::row_from(
            &s.controls.capacity.snapshot(now),
            supply_counts(&o, &s.control.ledger),
            now,
        ),
        Err(e) => return bad(e.to_string()),
    };
    let epochs = crate::epochs::operator().and_then(|e| {
        let clock = e.clock()?;
        let rows = e.plan()?;
        let now_s = now / 1000;
        Some(
            rows.iter()
                .filter(|r| r.epoch != clock.current())
                .map(|r| {
                    json!({
                        "epoch": r.epoch,
                        "starts_at": now_s + (clock.hours_until(r.epoch) * 3600.0) as u64,
                        "hours_in_window": r.hours_in_window,
                        "capacity_tih": r.capacity_tih,
                        "owed_tih": r.owed_tih,
                        "free_tih": r.free_tih,
                    })
                })
                .collect::<Vec<_>>(),
        )
    });
    let mined: Vec<Value> = s
        .reliability
        .as_ref()
        .and_then(|r| r.store(OPERATOR_MINT))
        .map(|st| {
            st.summaries(crate::supply::KEEP_ROWS)
                .into_iter()
                .map(|h| json!({ "hour": h.hour, "work_tih": h.work_tih }))
                .collect()
        })
        .unwrap_or_default();
    Json(json!({
        "tih_per_thh": hashu_core::denom::TIH_PER_THH,
        "rows": h.rows(),
        "live": live,
        "epochs": epochs.unwrap_or_default(),
        "mined": mined,
    }))
    .into_response()
}

/// Keep the capacity book's "owed" current so quotes are capped against it.
pub async fn run_owed_refresher(
    mint: Arc<Mint>,
    ledger: Arc<RedemptionLedger>,
    capacity: Arc<CapacityBook>,
    every: std::time::Duration,
    supply: Option<Arc<crate::supply::SupplyHistory>>,
) {
    let mut tick = tokio::time::interval(every);
    loop {
        tick.tick().await;
        match obligations(&mint, &ledger).await {
            Ok(o) => {
                let now = now_ms();
                capacity.set_owed(o.total_owed(), now);
                capacity.set_sold(o.stock_sold as f64);
                capacity.refresh_live(now);
                if let Some(h) = &supply {
                    h.observe(&capacity.snapshot(now), supply_counts(&o, &ledger), now);
                }
            }
            Err(e) => tracing::warn!(error = %e, "could not count obligations"),
        }
    }
}

async fn operator_json(s: &OperatorState) -> anyhow::Result<Value> {
    let o = obligations(&s.mint, &s.control.ledger).await?;
    s.controls.capacity.set_owed(o.total_owed(), now_ms());
    s.controls.capacity.set_sold(o.stock_sold as f64);
    let sold_total: u64 = o.sold.values().sum();

    // ---- redemptions --------------------------------------------------
    let tracks = s.meter.tracks();
    // Which rigs each redemption's hashrate comes from right now.
    let rigs_on = s
        .control
        .router
        .as_ref()
        .map(|r| r.rigs_by_redemption())
        .unwrap_or_default();
    // When each open one should be filled under the router's rules.
    let finish_in = s
        .control
        .router
        .as_ref()
        .map(|r| r.finish_times())
        .unwrap_or_default();
    let redemptions: Vec<Value> = s
        .control
        .ledger
        .all()
        .iter()
        .map(|r| {
            let id = r.id.to_string();
            let filled = r.accumulated_hashes as f64 / HASHES_PER_TIH as f64;
            let remaining = (r.amount_tih as f64 - filled).max(0.0);
            let t = tracks.iter().find(|t| t.id == id);
            json!({
                "id": id,
                "pool_url": r.pool_url,
                "worker_name": r.worker_name,
                "amount_tih": r.amount_tih,
                "filled_tih": filled,
                // Whole TiH each pool got, adding up to the delivered total.
                "pool_tih": r.pool_tih().iter().map(|(p, tih)| json!({
                    "pool_url": p.pool_url,
                    "worker_name": p.worker_name,
                    "tih": tih,
                })).collect::<Vec<_>>(),
                "remaining_tih": remaining,
                "stop_charge_tih": r.settle_preview().map(|(c, _)| c),
                "stop_change_tih": r.settle_preview().map(|(_, m)| m),
                "progress": if r.target_hashes == 0 { 1.0 } else {
                    (r.accumulated_hashes as f64 / r.target_hashes as f64).min(1.0)
                },
                "state": r.state.as_str(),
                // "redeemer" or "operator" while paused, else null.
                "paused_by": r.paused_by.map(|p| p.as_str()),
                "spent_tih": r.is_finished().then(|| r.spent_tih()),
                "change_tih": r.is_finished().then(|| r.change_tih()),
                "opened_ms": t.map(|t| t.opened_ms),
                "completed_ms": t.and_then(|t| t.completed_ms),
                // Seconds until it should be filled, sharing the rigs with
                // the other open orders as the router does; null while
                // paused, finished or without an estimate.
                "finish_in_s": finish_in.get(&r.id),
                // Rigs routed to it now, with their hashrate estimate
                // (null until a rig has enough shares).
                "rigs": rigs_on.get(&r.id).map(|v| v.iter().map(|(rig, hs)| json!({
                    "rig": rig,
                    "hashrate_hs": hs,
                })).collect::<Vec<_>>()).unwrap_or_default(),
            })
        })
        .collect();

    // ---- price --------------------------------------------------------
    let msat_per_pih = s.sats.as_deref().and_then(msat_per_pih);
    let usdt_per_pih = s.usdt.as_deref().and_then(usdt_per_pih);

    let m = s.control.metrics.snapshot();
    let latest = s.meter.latest();
    let now = now_ms();
    let capacity = s.controls.capacity.snapshot(now);
    let heat = heat_json(
        s,
        &capacity,
        latest.as_ref().map(|l| l.hashrate_hs).unwrap_or(0.0),
        latest.as_ref().map(|l| l.total_hashes).unwrap_or(0.0),
        now,
    );
    Ok(json!({
        "now_ms": now_ms(),
        "started_ms": s.started_ms,
        "mint": {
            "name": s.info.name,
            "listen": s.info.mint_listen,
            "url": s.info.mint_url,
            "rails": s.info.rails,
            "min_redeem_tih": s.info.min_redeem_tih,
            "max_tih": s.info.max_tih,
            "controls": controls_json(s),
            "price": {
                "msat_per_pih": msat_per_pih,
                "usdt_per_pih": usdt_per_pih,
                "sats_per_th_day": msat_per_pih.map(|m| sats_per_th_day(m as f64)),
            },
        },
        "obligations": {
            "tih_sold": sold_total,
            "test_minted_tih": o.test_minted,
            "sold_by_rail": o.sold,
            "paid_not_minted_tih": o.paid_not_minted,
            "unpaid_quotes": o.quotes_open,
            "tih_in_circulation": o.in_circulation,
            "open_redemptions": o.open_count,
            "open_redemption_remaining_tih": o.open_remaining_tih,
            "total_tih_owed": o.total_owed(),
            "signed_tih": o.signed,
            "spent_tih": o.spent,
            "melting_tih": o.melting,
        },
        "capacity": capacity,
        "mrr": s.mrr.status(),
        "nicehash": s.nicehash.status(),
        // The last off-droplet backup; null without an ops database.
        "backups": match s.controls.backups.get() {
            Some(b) => b.status(now as i64).await,
            None => Value::Null,
        },
        "heat": heat,
        "proxy": {
            "stratum_bind": s.info.stratum_bind,
            // `{url, host, port}` miners connect to; differs from the
            // bind behind a port mapping.
            "stratum": s.info.stratum,
            "default_upstream": s.control.default_upstream,
            // How a new rig names itself to mine for this mint (the
            // operator app's "Add worker"); null without a proxy router.
            "workers": s.control.router.as_ref().map(|r| {
                let mut n = r.rig_naming();
                n["secret_source"] = json!(s.controls.rig_secret().map(|(_, src)| src));
                n
            }),
            "metrics": {
                "connections_accepted": m.connections_accepted,
                "shares_submitted": m.shares_submitted,
                "shares_accepted": m.shares_accepted,
                "shares_rejected": m.shares_rejected,
                "shares_credited": m.shares_credited,
            },
            "hashrate_hs": latest.as_ref().map(|l| l.hashrate_hs).unwrap_or(0.0),
            "total_hashes": latest.as_ref().map(|l| l.total_hashes).unwrap_or(0.0),
            "window_s": s.meter.window().as_secs_f64(),
        },
        "redemptions": redemptions,
        "current": s.meter.current_track(),
        // Hosted-mint waitlist sign-ups, or null when --waitlist is off.
        "waitlist": s.waitlist.as_ref().map(|w| w.len()),
    }))
}

/// Heat estimate: the work through the proxy and into redemptions, times
/// the fleet's J/TH (from rig names, else the operator's default).
fn heat_json(
    s: &OperatorState,
    capacity: &hashu_mint::capacity::CapacitySnapshot,
    hashrate_hs: f64,
    total_hashes: f64,
    now: u64,
) -> Value {
    let eff = heat::fleet_efficiency(&capacity.rentals, s.controls.heat_j_per_th(), now);
    let j = eff.j_per_th;
    // Every accepted share, default pool included (carried across restarts
    // with an ops database, else since the daemon started).
    let proxy_tih = total_hashes / HASHES_PER_TIH as f64;
    // Work delivered to redeemers, all time (the ledger is persisted).
    let redeemed_tih: f64 = s
        .control
        .ledger
        .all()
        .iter()
        .map(|r| r.accumulated_hashes as f64 / HASHES_PER_TIH as f64)
        .fold(0.0, |a, b| a + b);
    let now_ths = hashrate_hs / 1e12;
    let kwh = |tih: f64| heat::kwh(tih, j);
    json!({
        "efficiency": eff,
        "kwh_per_tih": kwh(1.0),
        "now_kw": heat::kw(now_ths, j),
        "now_btu_per_h": heat::kw(now_ths, j) * heat::BTU_PER_KWH,
        "rented_kw": heat::kw(capacity.rented_ths, j),
        "proxy_since_start": {
            "tih": proxy_tih,
            "kwh": kwh(proxy_tih),
            "btu": kwh(proxy_tih) * heat::BTU_PER_KWH,
        },
        "redeemed": {
            "tih": redeemed_tih,
            "kwh": kwh(redeemed_tih),
            "btu": kwh(redeemed_tih) * heat::BTU_PER_KWH,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rig_rates_sum_per_worker() {
        let m = rates_by_worker(vec![
            ("hashu.mrr".into(), 1e12),
            ("hashu.bitaxe".into(), 5e11),
            ("hashu.mrr".into(), 2e12),
            ("hashu.mrr".into(), 3e12),
        ]);
        assert_eq!(m.len(), 2);
        assert_eq!(m["hashu.mrr"], (6e12, 3));
        assert_eq!(m["hashu.bitaxe"], (5e11, 1));
    }

    /// The dashboard carries the operator app's icon as data URLs.
    #[test]
    fn page_has_operator_icon() {
        use base64::Engine;
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        assert!(!PAGE_HTML.contains(ICON_SLOT));
        assert!(PAGE_HTML.contains(&format!(
            "rel=\"icon\" type=\"image/png\" sizes=\"32x32\" href=\"data:image/png;base64,{}\"",
            b64(ICON_32)
        )));
        assert!(PAGE_HTML.contains(&format!(
            "rel=\"apple-touch-icon\" sizes=\"180x180\" href=\"data:image/png;base64,{}\"",
            b64(ICON_180)
        )));
    }

    /// Each sealed epoch's ehash is turned into the TiH it stands for at its
    /// own pool's share scale; a flat epoch, an unknown unit or a pool that
    /// doesn't answer gives null.
    #[tokio::test]
    async fn sealed_ehash_is_counted_as_work_at_each_pools_scale() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let main = MockServer::start().await;
        let backup = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/ehash/epochs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"epochs": [
                {"unit": "a1", "share_scale": 13},
                {"unit": "a2", "share_scale": null},
            ]})))
            .mount(&main)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/ehash/epochs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"epochs": [
                {"unit": "b1", "share_scale": 10},
            ]})))
            .mount(&backup)
            .await;
        let mut sealed = json!({
            "k1": {"epoch": 1, "ehash": {"a1": 10, "a2": 3, "a9": 1, "b1": 5},
                   "pools": {"b1": backup.uri()}},
            "k2": {"epoch": 2, "ehash": {}},
            "k3": {"epoch": 3, "ehash": {"c1": 2}, "pools": {"c1": "http://127.0.0.1:9"}},
        });
        add_ehash_tih(&mut sealed, Some(&main.uri())).await;
        assert_eq!(
            sealed["k1"]["ehash_tih"],
            json!({"a1": 320, "a2": null, "a9": null, "b1": 20})
        );
        assert_eq!(sealed["k2"]["ehash_tih"], json!({}));
        assert_eq!(sealed["k3"]["ehash_tih"], json!({"c1": null}));
        // Nothing sealed, or no main pool: nothing to look up.
        let mut none = json!({});
        add_ehash_tih(&mut none, None).await;
        assert_eq!(none, json!({}));
        let mut orphan = json!({"k": {"ehash": {"a1": 1}}});
        add_ehash_tih(&mut orphan, None).await;
        assert_eq!(orphan["k"]["ehash_tih"], json!({"a1": null}));
        let mut not_obj = json!(null);
        add_ehash_tih(&mut not_obj, None).await;
    }

    /// The header shows which build of the mine answered (`build` in
    /// `/api/operator`).
    #[test]
    fn page_shows_the_mine_build() {
        let page = PAGE_HTML.as_str();
        assert!(page.contains("buildText(op.build)"));
        assert!(page.contains("function buildText"));
    }

    /// The dashboard is split into the operator app's tabs: every tab has a
    /// button and a panel, and every card sits in exactly one panel.
    #[test]
    fn page_has_one_panel_per_tab_and_every_card_in_a_panel() {
        let page = PAGE_HTML.as_str();
        for tab in [
            "overview",
            "redemptions",
            "sales",
            "stock",
            "rentals",
            "planner",
            "messages",
            "prices",
        ] {
            assert!(
                page.contains(&format!("data-tab=\"{tab}\"")),
                "{tab} button"
            );
            assert_eq!(
                page.matches(&format!("id=\"tab-{tab}\"")).count(),
                1,
                "{tab} panel"
            );
        }
        let body = &page
            [page.find("<nav class=\"tabs\"").expect("tab bar")..page.find("</main>").unwrap()];
        for card in [
            "h-rate", "h-red", "h-list", "h-sales", "h-inbox", "h-plan", "h-supply", "h-ctl",
            "h-ehash", "h-cap", "h-live", "h-mrr", "h-nh", "h-heat", "h-eff", "h-test", "h-obl",
            "h-proxy", "h-ar", "h-rigs", "h-rsec", "h-dpool", "h-satm",
        ] {
            assert_eq!(
                body.matches(&format!("aria-labelledby=\"{card}\"")).count(),
                1,
                "{card}"
            );
        }
        assert!(!page.contains("/*HASHU_AMOUNT_JS*/"));
    }

    /// The dashboard has the operator app's own-mine settings: rigs with
    /// Add worker and the rig secret on Overview, the default pool there
    /// too, and sats from other mints on Prices, each calling its API.
    #[test]
    fn page_has_the_operator_app_settings() {
        let page = PAGE_HTML.as_str();
        let panel = |tab: &str| {
            let start = page.find(&format!("id=\"tab-{tab}\"")).expect(tab);
            let rest = &page[start..];
            &rest[..rest[1..]
                .find("<div class=\"panel\"")
                .map_or(rest.len(), |i| i + 1)]
        };
        let overview = panel("overview");
        for card in ["h-rigs", "h-rsec", "h-dpool"] {
            assert!(
                overview.contains(&format!("aria-labelledby=\"{card}\"")),
                "{card}"
            );
        }
        assert!(overview.contains("id=\"btn-aw-copy\""), "add worker");
        assert!(panel("prices").contains("aria-labelledby=\"h-satm\""));
        for path in ["api/rig-secret", "api/default-pool", "api/sat-mints"] {
            assert!(page.contains(&format!("api('{path}')")), "{path} GET");
            assert!(page.contains(&format!("postJson('{path}'")), "{path} POST");
        }
    }

    /// The renting card can go back to the mine's own rentals password,
    /// and says whether each running rental is mining here.
    #[test]
    fn renting_card_resets_the_password_and_shows_the_link() {
        let page = PAGE_HTML.as_str();
        assert!(
            page.contains("id=\"btn-ar-reset\" type=\"button\" hidden>Use the mine's password<")
        );
        assert!(page.contains("setAutorent({ pool: { pass: '' } }"));
        assert!(page.contains("id=\"btn-ar-copy\""));
        assert!(page.contains("copyText(d.pool.pass || '', $('btn-ar-copy'))"));
        for k in ["counted:", "uncounted:", "offline:"] {
            assert!(page.contains(k), "{k}");
        }
    }

    /// MRR (key + automatic renting) and NiceHash live on the Rentals tab,
    /// each under its own heading, not on Stock.
    #[test]
    fn rental_cards_sit_on_the_rentals_tab() {
        let page = PAGE_HTML.as_str();
        let panel = |tab: &str| {
            let start = page.find(&format!("id=\"tab-{tab}\"")).expect(tab);
            let rest = &page[start..];
            &rest[..rest[1..]
                .find("<div class=\"panel\"")
                .map_or(rest.len(), |i| i + 1)]
        };
        let rentals = panel("rentals");
        let mrr = rentals.find(">MiningRigRentals</h2>").expect("MRR heading");
        let nh = rentals.find(">NiceHash</h2>").expect("NiceHash heading");
        assert!(mrr < nh);
        for card in ["h-mrr", "h-ar", "h-surf"] {
            let at = rentals
                .find(&format!("aria-labelledby=\"{card}\""))
                .unwrap();
            assert!(mrr < at && at < nh, "{card} under MiningRigRentals");
        }
        assert!(rentals.find("aria-labelledby=\"h-nh\"").unwrap() > nh);
        let stock = panel("stock");
        for card in ["h-mrr", "h-ar", "h-nh"] {
            assert!(
                !stock.contains(&format!("aria-labelledby=\"{card}\"")),
                "{card} off Stock"
            );
        }
    }

    #[test]
    fn trusted_sat_mints_are_normalized_capped_and_saved() {
        assert!(normalize_mint_url("mint.example").is_err());
        assert!(normalize_mint_url("ftp://mint.example").is_err());
        assert!(normalize_mint_url("https://").is_err());
        assert_eq!(
            normalize_mint_url(" https://Mint.Example/ ").unwrap(),
            "https://mint.example"
        );
        let c = MintControls::new(0);
        assert!(!c.remove_trusted_sat_mint("nonsense"));
        for i in 0..MAX_TRUSTED_SAT_MINTS {
            c.add_trusted_sat_mint(&format!("https://m{i}.example/"))
                .unwrap();
        }
        assert!(c.trusts_sat_mint("https://m0.example"));
        assert!(!c.trusts_sat_mint("not a url"));
        // The same one again is fine; one more is not.
        assert!(c.add_trusted_sat_mint("https://m0.example").is_ok());
        assert!(c.add_trusted_sat_mint("https://more.example").is_err());
        for i in 0..MAX_TRUSTED_EHASH_MINTS {
            c.add_trusted_ehash_mint(&format!("https://p{i}.example/"))
                .unwrap();
        }
        assert!(c.add_trusted_ehash_mint("https://more.example").is_err());
        assert_eq!(
            c.trusted_ehash_mint("https://P0.example/").as_deref(),
            Some("https://p0.example")
        );
        assert_eq!(c.trusted_ehash_mint("not a url"), None);
        assert!(c.remove_trusted_ehash_mint("https://p0.example"));
        assert!(!c.remove_trusted_ehash_mint("https://p0.example"));

        // A saved entry that isn't a mint URL is skipped, the rest kept.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("operator-settings.json");
        std::fs::write(
            &path,
            r#"{"trusted_sat_mints": ["https://a.example", "nope"]}"#,
        )
        .unwrap();
        let c = MintControls::new(0);
        c.persist_to(path.clone()).unwrap();
        assert_eq!(c.trusted_sat_mints(), vec!["https://a.example".to_string()]);
    }

    #[derive(Debug)]
    struct Flat(u64);
    impl TihPricer for Flat {
        fn price(&self, tih: u64) -> Result<u64, PricingError> {
            Ok(self.0 * tih)
        }
    }

    #[test]
    fn hashes_dm_is_a_nut18_payload() {
        assert_eq!(fmt_hashes(12), "12 TiH");
        assert_eq!(fmt_hashes(1536), "1.5 PiH (1,536 TiH)");
        assert_eq!(fmt_hashes(1 << 22), "4 EiH (4,194,304 TiH)");
        assert_eq!(
            hashes_memo("", 1024, "https://mint.example", None),
            "1 PiH (1,024 TiH) of hashes from https://mint.example"
        );
        assert_eq!(
            hashes_memo("", 12, "https://mint.example", Some(461)),
            "12 TiH of hashes from https://mint.example, dated to epoch 461 (from block 929,376)"
        );
        assert_eq!(hashes_memo("Thanks!", 1, "u", Some(461)), "Thanks!");
        let proof: cdk::nuts::Proof = serde_json::from_value(json!({
            "amount": 1024,
            "id": "00ad268c4d1f5826",
            "secret": "a".repeat(64),
            "C": "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        }))
        .unwrap();
        let v: Value = serde_json::from_str(&hashes_payload(
            "https://mint.example",
            "Thanks!",
            &vec![proof],
        ))
        .unwrap();
        assert_eq!(v["mint"], "https://mint.example");
        assert_eq!(v["unit"], "tih");
        assert_eq!(v["memo"], "Thanks!");
        assert_eq!(v["proofs"][0]["amount"], 1024);
        assert_eq!(v["proofs"][0]["id"], "00ad268c4d1f5826");
        assert!(v["proofs"][0]["C"].as_str().unwrap().starts_with("02"));
    }

    #[test]
    fn public_status_leaves_out_buyers_pools() {
        let mut v = json!({
            "default_upstream": "pool:3333",
            "redemptions": [{ "id": "ab", "pool_url": "stratum+tcp://p:3333", "worker_name": "alice.1", "progress": 0.5 }],
        });
        redact_status(&mut v);
        let r = &v["redemptions"][0];
        assert!(r.get("pool_url").is_none() && r.get("worker_name").is_none());
        assert_eq!(r["progress"], 0.5);
        assert_eq!(v["default_upstream"], "pool:3333");
    }

    #[test]
    fn markup_applies_and_pause_refuses() {
        let c = Arc::new(MintControls::new(0));
        c.capacity.set_limit(Some(false));
        let p = ControlledPricer::new(Arc::new(Flat(40)), c.clone());
        assert_eq!(p.price(2).unwrap(), 80);
        c.set_markup_bps(2_500).unwrap();
        assert_eq!(p.price(2).unwrap(), 100);
        c.set_issuance_paused(true);
        assert_eq!(p.price(2), Err(PricingError::Paused));
        // The GUI still shows what it would cost.
        assert_eq!(p.quote(2).unwrap(), 100);
        c.set_issuance_paused(false);
        assert_eq!(p.price(1).unwrap(), 50);
    }

    #[test]
    fn the_current_epoch_stops_selling_before_it_ends() {
        let c = Arc::new(MintControls::new(0));
        c.capacity.set_limit(Some(false));
        let p = ControlledPricer::new(Arc::new(Flat(40)), c.clone());
        assert_eq!(c.epoch_end_pause_hours(), DEFAULT_EPOCH_END_PAUSE_HOURS);
        // Epochs off: nothing closes.
        assert_eq!(c.current_epoch_closed(), None);
        let e = Arc::new(Epochs::open(&[3u8; 32], vec![1, 2, 4], None).unwrap());
        // 30 blocks (5 h) left in epoch 10.
        e.set_clock(hashu_core::epoch::EpochClock::new(11 * 2016 - 31));
        c.attach_epochs(e.clone());
        assert_eq!(e.close_hours(), DEFAULT_EPOCH_END_PAUSE_HOURS);
        let why = c.current_epoch_closed().unwrap();
        assert_eq!(p.price(2), Err(PricingError::EpochEnding(why.clone())));
        assert_eq!(
            p.price_quote(2).map(|q| q.price),
            Err(PricingError::EpochEnding(why))
        );
        // The next epoch still sells.
        let future = crate::epochs::FUTURE_EPOCH_QUOTE.sync_scope((), || p.price(2));
        assert_eq!(future.unwrap(), 80);
        // A shorter pause than what is left: on sale again.
        c.set_epoch_end_pause_hours(4.0).unwrap();
        assert_eq!(e.close_hours(), 4.0);
        assert_eq!(p.price(2).unwrap(), 80);
        assert!(c.set_epoch_end_pause_hours(-1.0).is_err());
        assert!(c.set_epoch_end_pause_hours(337.0).is_err());
        assert_eq!(c.epoch_end_pause_hours(), 4.0);
        c.set_epoch_end_pause_hours(0.0).unwrap();
        assert_eq!(c.current_epoch_closed(), None);
    }

    #[test]
    fn fixed_price_skips_markup_and_needs_a_price() {
        let c = Arc::new(MintControls::new(2_500));
        c.capacity.set_limit(Some(false));
        // No market source: market mode can't be chosen.
        assert!(c.set_price(Some(PriceMode::Market), None).is_err());
        c.set_market(MarketSource {
            name: "mrr",
            oracle: Arc::new(hashu_core::hashprice::SampleBuffer::new(
                4,
                std::time::Duration::from_secs(60),
            )),
        });
        assert_eq!(c.price_mode(), PriceMode::Market);
        // Fixed needs a price, and a bad one changes nothing.
        assert!(c.set_price(Some(PriceMode::Fixed), None).is_err());
        assert!(c.set_price(Some(PriceMode::Fixed), Some(0.0)).is_err());
        assert_eq!(c.price_mode(), PriceMode::Market);

        let hp = ControlledPricer::new(Arc::new(Flat(40)), c.clone());
        let own = ControlledPricer::own_price(Arc::new(Flat(40)), c.clone());
        assert_eq!(hp.price(2).unwrap(), 100);
        c.set_price(Some(PriceMode::Fixed), Some(600.0)).unwrap();
        assert_eq!(c.fixed_msat_per_pih(), Some(600.0));
        // The hashprice rail sells at the typed price; a rail with its own
        // fixed price keeps the markup.
        assert_eq!(hp.price(2).unwrap(), 80);
        assert_eq!(own.price(2).unwrap(), 100);

        // The oracle follows the fixed price, then the market (none fresh
        // here, so the fixed price covers).
        let o = ControlledOracle(c.clone());
        let at = |o: &ControlledOracle| {
            msat_per_pih_from_sats_per_ths(o.sample_at(SystemTime::now()).unwrap())
        };
        assert!((at(&o) - 600.0).abs() < 1e-9);
        c.set_price(Some(PriceMode::Market), Some(700.0)).unwrap();
        assert!((at(&o) - 700.0).abs() < 1e-9);
    }

    #[test]
    fn rental_price_follows_rental_cost_then_market_then_fixed() {
        let c = Arc::new(MintControls::new(1_000));
        let market = Arc::new(hashu_mint::oracle::mrr::MrrOracle::new(
            4,
            std::time::Duration::from_secs(3600),
        ));
        c.set_market(MarketSource {
            name: "mrr",
            oracle: market.clone(),
        });
        // No fallback either: the oracle has nothing.
        c.set_price(Some(PriceMode::Rental), None).unwrap();
        assert_eq!(c.price_mode(), PriceMode::Rental);
        assert_eq!(PriceMode::parse("rental"), Some(PriceMode::Rental));
        assert_eq!(PriceMode::Rental.as_str(), "rental");
        let o = ControlledOracle(c.clone());
        let at = |o: &ControlledOracle| {
            o.sample_at(SystemTime::now())
                .map(msat_per_pih_from_sats_per_ths)
        };
        assert_eq!(at(&o), None);
        assert!(o.latest().is_none());
        // The fixed price covers, then the market.
        c.set_price(None, Some(500.0)).unwrap();
        assert!((at(&o).unwrap() - 500.0).abs() < 1e-9);
        let per_msat = 1.0 / msat_per_pih_from_sats_per_ths(1.0);
        market.push(hashu_core::hashprice::HashpriceSample::from_sats_per_ths(
            SystemTime::now(),
            650.0 * per_msat,
        ));
        assert!((at(&o).unwrap() - 650.0).abs() < 1e-6);
        assert_eq!(c.rental_msat_per_pih(), None);
        // A rental with a known cost wins over both; one without is ignored.
        let end_ms = now_ms() + 3_600_000;
        c.capacity.set_mrr(
            Ok(vec![
                hashu_mint::capacity::Rental {
                    id: "1".into(),
                    label: String::new(),
                    ths: 10.0,
                    end_ms,
                    sats_per_th: Some(800.0 * per_msat),
                },
                hashu_mint::capacity::Rental {
                    id: "2".into(),
                    label: String::new(),
                    ths: 10.0,
                    end_ms,
                    sats_per_th: None,
                },
            ]),
            now_ms(),
        );
        assert!((c.rental_msat_per_pih().unwrap() - 800.0).abs() < 1e-6);
        assert!((at(&o).unwrap() - 800.0).abs() < 1e-6);
        let latest = o.latest().unwrap();
        assert!((msat_per_pih_from_sats_per_ths(latest.sats_per_ths) - 800.0).abs() < 1e-6);
        // The markup applies on top, as in market mode.
        let p = ControlledPricer::new(Arc::new(Flat(40)), c.clone());
        assert_eq!(p.quote(2).unwrap(), 88);
        // Market mode ignores the rentals' cost; fixed ignores everything.
        c.set_price(Some(PriceMode::Market), None).unwrap();
        assert!((at(&o).unwrap() - 650.0).abs() < 1e-6);
        c.set_price(Some(PriceMode::Fixed), None).unwrap();
        assert!((at(&o).unwrap() - 500.0).abs() < 1e-9);
    }

    #[test]
    fn price_tiers_by_purchase_size() {
        let c = Arc::new(MintControls::new(0));
        c.capacity.set_limit(Some(false));
        c.set_price(Some(PriceMode::Planned), Some(500.0)).unwrap();
        // Flat(1): 1 sat per TiH, so 1,000 PiH quotes 1,024,000.
        let p = ControlledPricer::new(Arc::new(Flat(1)), c.clone());
        let micro = ControlledPricer::new(Arc::new(Flat(1)), c.clone());
        // No planner: one tier, no cap.
        assert_eq!(
            msat_tiers(&p),
            vec![json!({ "up_to_tih": null, "msat_per_pih": 1_024_000 })]
        );
        // Twice the price up to 64 PiH, the same as now above.
        c.set_planned_price(Arc::new(|tih| {
            Some(if tih <= 64.0 * 1024.0 { 1_000.0 } else { 500.0 })
        }));
        assert_eq!(
            msat_tiers(&p),
            vec![
                json!({ "up_to_tih": 64 * 1024, "msat_per_pih": 2_048_000 }),
                json!({ "up_to_tih": null, "msat_per_pih": 1_024_000 }),
            ]
        );
        assert_eq!(
            usdt_tiers(&micro)[0]["usdt_per_pih"],
            json!(2_048_000_000.0 / 1e12)
        );
        // A tier's price is what a quote of that size pays per PiH.
        assert_eq!(p.quote(64 * 1024).unwrap(), 2 * 64 * 1024);
        assert_eq!(p.quote(65 * 1024).unwrap(), 65 * 1024);
        // A rail with its own price, or another mode: one tier.
        let own = ControlledPricer::own_price(Arc::new(Flat(1)), c.clone());
        assert_eq!(usdt_tiers(&own).len(), 1);
        c.set_price(Some(PriceMode::Rental), None).unwrap();
        assert_eq!(msat_tiers(&p).len(), 1);
        // No price at all: none.
        let none = ControlledPricer::new(Arc::new(NoPrice), c);
        assert!(msat_tiers(&none).is_empty());
    }

    #[derive(Debug)]
    struct NoPrice;
    impl TihPricer for NoPrice {
        fn price(&self, _: u64) -> Result<u64, PricingError> {
            Err(PricingError::Paused)
        }
    }

    #[test]
    fn planned_price_scales_each_purchase_by_size_then_falls_back() {
        let c = Arc::new(MintControls::new(2_500));
        c.capacity.set_limit(Some(false));
        c.set_price(Some(PriceMode::Planned), Some(500.0)).unwrap();
        assert_eq!(PriceMode::parse("planned"), Some(PriceMode::Planned));
        assert_eq!(PriceMode::Planned.as_str(), "planned");
        let p = ControlledPricer::new(Arc::new(Flat(40)), c.clone());
        let own = ControlledPricer::own_price(Arc::new(Flat(40)), c.clone());
        // No planner: the fallback (fixed, here) stands, plus the markup.
        assert_eq!(c.planned_msat_per_pih(8.0), None);
        assert_eq!(p.quote(10).unwrap(), 500);
        // 1,000 msat per PiH up to 8 TiH, nothing to rent above.
        c.set_planned_price(Arc::new(|tih| (tih <= 8.0).then_some(1_000.0)));
        assert_eq!(c.planned_msat_per_pih(8.0), Some(1_000.0));
        // Twice the price it follows, then the markup.
        assert_eq!(p.quote(8).unwrap(), 800);
        assert_eq!(p.quote(10).unwrap(), 500);
        // A rail with its own price keeps it.
        assert_eq!(own.quote(8).unwrap(), 400);
        // Future epochs aren't redeemed right after buying.
        let future = crate::epochs::FUTURE_EPOCH_QUOTE.sync_scope((), || p.quote(8).unwrap());
        assert_eq!(future, 400);
        // Other modes ignore it.
        c.set_price(Some(PriceMode::Rental), None).unwrap();
        assert_eq!(p.quote(8).unwrap(), 400);
        // The running rentals' cost comes before the fallback.
        c.set_price(Some(PriceMode::Planned), None).unwrap();
        let per_msat = 1.0 / msat_per_pih_from_sats_per_ths(1.0);
        c.capacity.set_mrr(
            Ok(vec![hashu_mint::capacity::Rental {
                id: "1".into(),
                label: String::new(),
                ths: 10.0,
                end_ms: now_ms() + 3_600_000,
                sats_per_th: Some(800.0 * per_msat),
            }]),
            now_ms(),
        );
        let o = ControlledOracle(c.clone());
        let at = msat_per_pih_from_sats_per_ths(o.sample_at(SystemTime::now()).unwrap());
        assert!((at - 800.0).abs() < 1e-6);
    }

    #[test]
    fn rental_price_mode_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("operator-settings.json");
        let c = MintControls::new(0);
        c.persist_to(path.clone()).unwrap();
        c.set_price(Some(PriceMode::Rental), None).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["price_source"], "rental");
        let c2 = MintControls::new(0);
        c2.persist_to(path).unwrap();
        assert_eq!(c2.price_mode(), PriceMode::Rental);
    }

    #[test]
    fn capacity_caps_quotes() {
        let book = Arc::new(CapacityBook::new());
        let c = Arc::new(MintControls::with_capacity(0, book.clone()));
        let p = ControlledPricer::new(Arc::new(Flat(40)), c);
        // No rentals configured: nothing to sell.
        assert!(matches!(
            p.price(1),
            Err(PricingError::SoldOut {
                requested: 1,
                available: 0
            })
        ));
        book.set_manual(vec![hashu_mint::capacity::Rental {
            id: "r1".into(),
            label: String::new(),
            ths: 10.0,
            end_ms: now_ms() + 3 * 3_600_000 + 60_000,
            sats_per_th: None,
        }]);
        // 10 TH/s for ~3 h ≈ 30.2 THH, 5 THH owed: ≈ 25.2 THH ≈ 82,400 TiH.
        // The rental burns ≈ 9 TiH per ms, so leave some slack.
        let thh = hashu_core::denom::TIH_PER_THH;
        book.set_owed(5.0 * thh, now_ms());
        let avail = book.snapshot(now_ms()).available_tih.unwrap();
        assert!(
            (25.0 * thh..25.2 * thh).contains(&(avail as f64)),
            "{avail}"
        );
        assert_eq!(p.price(80_000).unwrap(), 3_200_000);
        assert!(matches!(
            p.price(avail + 1),
            Err(PricingError::SoldOut { requested, .. }) if requested == avail + 1
        ));
    }

    #[test]
    fn heat_default_is_bounded() {
        let c = MintControls::new(0);
        assert_eq!(c.heat_j_per_th(), heat::DEFAULT_J_PER_TH);
        c.set_heat_j_per_th(17.5).unwrap();
        assert_eq!(c.heat_j_per_th(), 17.5);
        assert!(c.set_heat_j_per_th(0.0).is_err());
        assert!(c.set_heat_j_per_th(f64::NAN).is_err());
        assert_eq!(c.heat_j_per_th(), 17.5);
    }

    #[test]
    fn markup_is_bounded_and_never_bills_zero() {
        let c = Arc::new(MintControls::new(0));
        assert!(c.set_markup_bps(-10_000).is_err());
        assert!(c.set_markup_bps(MAX_MARKUP_BPS + 1).is_err());
        c.set_markup_bps(MIN_MARKUP_BPS).unwrap();
        c.capacity.set_limit(Some(false));
        let p = ControlledPricer::new(Arc::new(Flat(1)), c);
        assert_eq!(p.price(1).unwrap(), 1);
    }

    #[test]
    fn settings_survive_restart() {
        let dir = std::env::temp_dir().join(format!(
            "hashu-settings-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("operator-settings.json");

        let c = MintControls::new(0);
        c.persist_to(path.clone()).unwrap();
        // Nothing saved yet: the flags stand.
        assert_eq!(c.markup_bps(), 0);
        assert!(!c.issuance_paused());
        c.set_markup_bps(1_500).unwrap();
        c.set_issuance_paused(true);
        c.set_heat_j_per_th(21.0).unwrap();
        c.set_epoch_end_pause_hours(6.0).unwrap();

        // A restart with different flags keeps what the operator chose.
        let c2 = MintControls::new(300);
        c2.set_heat_j_per_th(30.0).unwrap();
        c2.persist_to(path.clone()).unwrap();
        assert_eq!(c2.markup_bps(), 1_500);
        assert!(c2.issuance_paused());
        assert_eq!(c2.heat_j_per_th(), 21.0);
        assert_eq!(c2.epoch_end_pause_hours(), 6.0);

        // The price source and fixed price survive too, over the flags.
        c2.set_market(MarketSource {
            name: "mrr",
            oracle: Arc::new(hashu_core::hashprice::SampleBuffer::new(
                4,
                std::time::Duration::from_secs(60),
            )),
        });
        c2.set_price(Some(PriceMode::Fixed), Some(612.5)).unwrap();
        let c4 = MintControls::new(0);
        c4.set_price_defaults(false, Some(600.0)).unwrap();
        c4.set_market(MarketSource {
            name: "mrr",
            oracle: Arc::new(hashu_core::hashprice::SampleBuffer::new(
                4,
                std::time::Duration::from_secs(60),
            )),
        });
        c4.persist_to(path.clone()).unwrap();
        assert_eq!(c4.price_mode(), PriceMode::Fixed);
        assert_eq!(c4.fixed_msat_per_pih(), Some(612.5));

        // Out-of-range saved values are ignored, the flag stays.
        std::fs::write(
            &path,
            r#"{"markup_bps": 999999999, "epoch_end_pause_hours": -3}"#,
        )
        .unwrap();
        let c3 = MintControls::new(300);
        c3.persist_to(path.clone()).unwrap();
        assert_eq!(c3.markup_bps(), 300);
        assert!(!c3.issuance_paused());
        assert_eq!(c3.epoch_end_pause_hours(), DEFAULT_EPOCH_END_PAUSE_HOURS);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The controlled oracle follows the market in market mode, with the
    /// fixed price covering while the market has no sample, and only the
    /// fixed price in fixed mode.
    #[test]
    fn controlled_oracle_follows_the_mode() {
        let controls = Arc::new(MintControls::new(0));
        let oracle = ControlledOracle(controls.clone());
        assert!(oracle.latest().is_none());
        let mut market =
            hashu_core::hashprice::SampleBuffer::new(4, std::time::Duration::from_secs(600));
        market.push(HashpriceSample::from_sats_per_ths(SystemTime::now(), 50.0));
        let source = MarketSource {
            name: "test",
            oracle: Arc::new(market),
        };
        assert!(format!("{source:?}").contains("test"));
        controls.set_market(source);
        assert_eq!(controls.market_name(), Some("test"));
        assert!(controls.market_msat_per_pih().is_some());
        assert_eq!(oracle.latest().unwrap().sats_per_ths, 50.0);

        // No fixed price yet: fixed mode can't be chosen.
        assert!(controls.set_price(Some(PriceMode::Fixed), None).is_err());
        controls
            .set_price(Some(PriceMode::Fixed), Some(600.0))
            .unwrap();
        let fixed = oracle.latest().unwrap().sats_per_ths;
        assert!((fixed - 600.0 / msat_per_pih_from_sats_per_ths(1.0)).abs() < 1e-9);
        controls.set_price(Some(PriceMode::Market), None).unwrap();
        assert_eq!(oracle.latest().unwrap().sats_per_ths, 50.0);

        let pricer = ControlledPricer::new(Arc::new(Flat(1)), controls);
        assert!(format!("{pricer:?}").contains("ControlledPricer"));
    }
}
