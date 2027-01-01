//! MiningRigRentals (MRR) rental-market hashprice adapter.
//! ARCHITECTURE.md §4.4.
//!
//! Prices hashrate at what it costs to *rent* SHA-256 hashrate right now,
//! independent of which chain it points at. That is the right price for a
//! Testnet4 mint: the block reward there is test sats, but the rigs mining it
//! are paid in real BTC. Pair it with the Esplora oracle's
//! [`real_difficulty`](super::esplora::real_difficulty) to turn a price into
//! the cost of one expected block.
//!
//! Reads the public, unauthenticated rig search
//! `GET /rig?type=<algo>&orderby=price&orderdir=asc&hash.type=ph` and takes the
//! floor: the lowest BTC price (BTC per PH per day, MRR's SHA-256 quote unit)
//! among rigs that are online, available and accept BTC. Same filter as
//! `fx-faucet/miner/btc-rent.py market`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use hashu_core::hashprice::{HashpriceOracle, HashpriceSample, SampleBuffer};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default MRR API v2 base URL.
pub const DEFAULT_BASE_URL: &str = "https://www.miningrigrentals.com/api/v2";

/// Default MRR algorithm category. `sha256ab` (overt AsicBoost) is the deep,
/// liquid SHA-256 market where modern ASICs list; `sha256` is the older,
/// thinner plain market.
pub const DEFAULT_ALGO: &str = "sha256ab";

/// Default poll cadence. Listings move slowly; 5 minutes is plenty.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(300);

/// Rigs requested per page.
const PAGE_SIZE: usize = 100;

/// Pages walked looking for an eligible rig before giving up.
const MAX_PAGES: usize = 10;

#[derive(Debug, thiserror::Error)]
pub enum MrrError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("mrr returned status {status}: {body}")]
    Status {
        status: reqwest::StatusCode,
        body: String,
    },
    #[error("mrr error: {0}")]
    Api(String),
    #[error("no online, available rig with a BTC price")]
    NoRigs,
}

/// One rental listing, normalised.
#[derive(Clone, Debug, PartialEq)]
pub struct Rig {
    pub id: u64,
    /// Advertised hashrate in PH/s.
    pub ph: f64,
    /// BTC per PH per day.
    pub btc_per_ph_day: f64,
    /// Minimum rental length in hours.
    pub min_hours: u32,
}

impl Rig {
    /// BTC cost of renting this rig for its minimum length.
    pub fn min_rental_btc(&self) -> f64 {
        self.btc_per_ph_day * self.ph / 24.0 * self.min_hours as f64
    }
}

/// Snapshot of the market's cheap end.
#[derive(Clone, Debug)]
pub struct MarketFloor {
    /// Cheapest eligible rig.
    pub floor: Rig,
    /// Eligible rigs seen while finding the floor.
    pub rigs_seen: usize,
    /// Total listings MRR reported for the query.
    pub total_listed: usize,
}

impl MarketFloor {
    /// The floor as a hashprice sample timestamped `t`.
    pub fn sample(&self, t: SystemTime) -> HashpriceSample {
        HashpriceSample::from_btc_per_ph_per_day(t, self.floor.btc_per_ph_day)
    }
}

/// HTTP client for MRR's public rig search.
#[derive(Clone)]
pub struct MrrClient {
    http: reqwest::Client,
    base: String,
    algo: String,
}

impl Default for MrrClient {
    fn default() -> Self {
        Self::new()
    }
}

impl MrrClient {
    pub fn new() -> Self {
        Self::with_base(DEFAULT_BASE_URL.to_string(), DEFAULT_ALGO.to_string())
    }

    pub fn with_base(base: String, algo: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .expect("reqwest client build");
        Self { http, base, algo }
    }

    /// Walk the price-ascending rig list until an eligible rig appears.
    pub async fn fetch_floor(&self) -> Result<MarketFloor, MrrError> {
        let url = format!("{}/rig", self.base);
        let mut offset = 0usize;
        let mut seen = Vec::new();
        let mut total = 0usize;
        for _ in 0..MAX_PAGES {
            let resp = self
                .http
                .get(&url)
                .header("Accept", "application/json")
                .query(&[
                    ("type", self.algo.as_str()),
                    ("count", &PAGE_SIZE.to_string()),
                    ("offset", &offset.to_string()),
                    ("orderby", "price"),
                    ("orderdir", "asc"),
                    ("hash.type", "ph"),
                ])
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                return Err(MrrError::Status { status, body });
            }
            let body: Value = resp.json().await?;
            let (records, page_total) = parse_page(&body)?;
            total = page_total;
            offset += records.len();
            seen.extend(records.iter().filter_map(normalise_rig));
            if !seen.is_empty() || records.is_empty() || offset >= total {
                break;
            }
        }
        floor_of(seen, total)
    }
}

impl MrrClient {
    /// Rigs for the dry-run renter ([`crate::autorent`]): online, available,
    /// with a BTC price and a minimum length of at most `max_min_hours`,
    /// cheapest first, up to `pages` pages of 100. Unauthenticated.
    pub async fn fetch_listing(
        &self,
        max_min_hours: u32,
        pages: usize,
    ) -> Result<Vec<crate::autorent::ListedRig>, MrrError> {
        self.fetch_listing_sized(max_min_hours, None, pages).await
    }

    /// [`Self::fetch_listing`] for rigs of `min..=max` TH/s only. The
    /// cheapest rigs are big ones, so small rigs can sit past the pages read
    /// unless the size is part of the query.
    pub async fn fetch_listing_sized(
        &self,
        max_min_hours: u32,
        ths: Option<(f64, f64)>,
        pages: usize,
    ) -> Result<Vec<crate::autorent::ListedRig>, MrrError> {
        let url = format!("{}/rig", self.base);
        let mut offset = 0usize;
        let mut out = Vec::new();
        for _ in 0..pages.max(1) {
            let mut query = vec![
                ("type", self.algo.clone()),
                ("count", PAGE_SIZE.to_string()),
                ("offset", offset.to_string()),
                ("orderby", "price".into()),
                ("orderdir", "asc".into()),
                ("hash.type", "ph".into()),
                ("minhours.max", max_min_hours.to_string()),
            ];
            if let Some((lo, hi)) = ths {
                // In PH/s, the query's hash.type.
                query.push(("hash.min", (lo / 1_000.0).to_string()));
                query.push(("hash.max", (hi / 1_000.0).to_string()));
            }
            let resp = self
                .http
                .get(&url)
                .header("Accept", "application/json")
                .query(&query)
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                return Err(MrrError::Status { status, body });
            }
            let body: Value = resp.json().await?;
            let (records, total) = parse_page(&body)?;
            offset += records.len();
            out.extend(records.iter().filter_map(listed_rig));
            if records.is_empty() || offset >= total {
                break;
            }
        }
        Ok(out)
    }
}

/// A listing for the renter: [`normalise_rig`]'s filter plus max length and
/// RPI ("new" or missing = no score yet). Prices are BTC per PH per day
/// because the query asks for `hash.type=ph`.
fn listed_rig(r: &Value) -> Option<crate::autorent::ListedRig> {
    let rig = normalise_rig(r)?;
    let max_hours = r
        .get("maxhours")
        .and_then(num)
        .unwrap_or(24.0)
        .max(rig.min_hours as f64);
    Some(crate::autorent::ListedRig {
        id: rig.id,
        ths: rig.ph * 1_000.0,
        sats_per_th_day: rig.btc_per_ph_day * 1e8 / 1_000.0,
        min_hours: rig.min_hours as f64,
        max_hours,
        rpi: r.get("rpi").and_then(num).filter(|x| x.is_finite()),
    })
}

fn parse_page(body: &Value) -> Result<(Vec<Value>, usize), MrrError> {
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        let msg = body
            .pointer("/data/message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| body.to_string());
        return Err(MrrError::Api(msg));
    }
    let data = body.get("data").cloned().unwrap_or(Value::Null);
    let records = data
        .get("records")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = data.get("total").and_then(num).unwrap_or(0.0) as usize;
    Ok((records, total))
}

fn floor_of(rigs: Vec<Rig>, total_listed: usize) -> Result<MarketFloor, MrrError> {
    let rigs_seen = rigs.len();
    let floor = rigs
        .into_iter()
        .min_by(|a, b| a.btc_per_ph_day.total_cmp(&b.btc_per_ph_day))
        .ok_or(MrrError::NoRigs)?;
    Ok(MarketFloor {
        floor,
        rigs_seen,
        total_listed,
    })
}

/// MRR sends most numbers as strings; accept either.
fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => matches!(s.as_str(), "1" | "true" | "yes"),
        _ => false,
    }
}

fn unit_to_ph(unit: &str) -> Option<f64> {
    Some(match unit.to_ascii_lowercase().as_str() {
        "hash" => 1e-15,
        "kh" => 1e-12,
        "mh" => 1e-9,
        "gh" => 1e-6,
        "th" => 1e-3,
        "ph" => 1.0,
        "eh" => 1e3,
        _ => return None,
    })
}

/// Keep a rig only if it is online, available and has an enabled BTC price.
fn normalise_rig(r: &Value) -> Option<Rig> {
    let price = r.pointer("/price/BTC")?;
    if !truthy(price.get("enabled")) {
        return None;
    }
    if r.pointer("/status/status").and_then(Value::as_str) != Some("available") {
        return None;
    }
    if !truthy(r.get("online")) {
        return None;
    }
    let btc_per_ph_day = num(price.get("price")?)?;
    let adv = r.pointer("/hashrate/advertised")?;
    let unit = adv.get("type").and_then(Value::as_str).unwrap_or("ph");
    let ph = num(adv.get("hash")?)? * unit_to_ph(unit)?;
    if ph <= 0.0 || btc_per_ph_day <= 0.0 {
        return None;
    }
    let min_hours = r
        .get("minhours")
        .and_then(num)
        .or_else(|| price.get("min_rental_length").and_then(num))
        .unwrap_or(3.0) as u32;
    Some(Rig {
        id: r.get("id").and_then(num)? as u64,
        ph,
        btc_per_ph_day,
        min_hours,
    })
}

/// Hashprice oracle backed by an MRR poller writing into a shared buffer.
#[derive(Clone)]
pub struct MrrOracle {
    buffer: Arc<Mutex<SampleBuffer>>,
}

impl MrrOracle {
    pub fn new(capacity: usize, max_staleness: Duration) -> Self {
        Self {
            buffer: Arc::new(Mutex::new(SampleBuffer::new(capacity, max_staleness))),
        }
    }

    /// Insert a sample directly. Mainly for tests and warm-starting.
    pub fn push(&self, sample: HashpriceSample) {
        if let Ok(mut b) = self.buffer.lock() {
            b.push(sample);
        }
    }

    /// Spawn a tokio task that reads the MRR floor every `poll_interval`.
    pub fn spawn_poller(
        &self,
        client: MrrClient,
        poll_interval: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let buffer = self.buffer.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(poll_interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                match client.fetch_floor().await {
                    Ok(floor) => {
                        let sample = floor.sample(SystemTime::now());
                        if let Ok(mut b) = buffer.lock() {
                            b.push(sample.clone());
                        }
                        tracing::debug!(
                            btc_per_ph_day = floor.floor.btc_per_ph_day,
                            rig = floor.floor.id,
                            "mrr hashprice sample",
                        );
                    }
                    Err(e) => tracing::warn!(error = %e, "mrr fetch failed"),
                }
            }
        })
    }
}

impl HashpriceOracle for MrrOracle {
    fn sample_at(&self, t: SystemTime) -> Option<f64> {
        self.buffer.lock().ok().and_then(|b| b.sample_at(t))
    }

    fn latest(&self) -> Option<HashpriceSample> {
        self.buffer.lock().ok().and_then(|b| b.latest())
    }
}

// ---- account: active rentals (signed API) -------------------------------

/// An active rental on the account, as capacity for the mint.
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveRental {
    pub id: String,
    pub rig_name: String,
    /// Advertised (paid-for) hashrate, TH/s.
    pub ths: f64,
    /// When the rental ends, unix seconds.
    pub end_unix: f64,
    /// What it cost per TH of work, sats, MRR's renter fee included
    /// ([`MRR_RENTER_FEE_BPS`]). `None` when MRR didn't say in BTC.
    pub sats_per_th: Option<f64>,
}

/// MRR's fee on top of the rig's price, paid by the renter: 3%. The
/// rental record's `paid` is the rig's price alone.
pub const MRR_RENTER_FEE_BPS: f64 = 300.0;

#[path = "mrr_rent.rs"]
mod rent;
pub use rent::{NewRental, RentalRecord, Rented};

/// Sats per TH (of work) a rental cost, fee included: from the rate in
/// `price_converted` (BTC per hash unit per day), else from `price.paid`
/// over the hours bought (`length` + `extended`) at `ths`.
fn rental_cost(r: &Value, ths: f64) -> Option<f64> {
    let btc = |p: &Value| {
        p.get("currency")
            .and_then(Value::as_str)
            .is_none_or(|c| c.eq_ignore_ascii_case("BTC"))
    };
    let by_rate = r.get("price_converted").filter(|p| btc(p)).and_then(|p| {
        let per_ph = unit_to_ph(p.get("type")?.as_str()?)?;
        let btc_per_ph_day = num(p.get("advertised")?)? / per_ph;
        Some(btc_per_ph_day * 1e8 / 1e3 / 86_400.0)
    });
    let by_paid = || {
        let p = r.get("price").filter(|p| btc(p))?;
        let paid = num(p.get("paid")?)?;
        let hours = num(r.get("length")?)? + r.get("extended").and_then(num).unwrap_or(0.0);
        Some(paid * 1e8 / (ths * hours * 3_600.0))
    };
    by_rate
        .filter(|c| c.is_finite() && *c > 0.0)
        .or_else(by_paid)
        .filter(|c| c.is_finite() && *c > 0.0)
        .map(|c| c * (1.0 + MRR_RENTER_FEE_BPS / 10_000.0))
}

/// Signed MRR API v2 client for the renter's own account. Every call carries
/// `x-api-key`, a strictly increasing `x-api-nonce` and
/// `x-api-sign = HMAC-SHA1(secret, key + nonce + endpoint)`, the same scheme
/// as `fx-faucet/miner/btc-rent.py`.
pub struct MrrAccount {
    http: reqwest::Client,
    base: String,
    algo: String,
    key: String,
    secret: String,
    last_nonce: Mutex<u64>,
}

impl std::fmt::Debug for MrrAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MrrAccount")
            .field("base", &self.base)
            .field("algo", &self.algo)
            .finish_non_exhaustive()
    }
}

impl MrrAccount {
    pub fn new(key: String, secret: String) -> Self {
        Self::with_base(DEFAULT_BASE_URL.into(), DEFAULT_ALGO.into(), key, secret)
    }

    pub fn with_base(base: String, algo: String, key: String, secret: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .expect("reqwest client build");
        Self {
            http,
            base,
            algo,
            key,
            secret,
            last_nonce: Mutex::new(0),
        }
    }

    fn nonce(&self) -> u64 {
        let now = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or_default();
        let mut last = self.last_nonce.lock().unwrap();
        *last = now.max(*last + 1);
        *last
    }

    fn sign(&self, nonce: u64, endpoint: &str) -> String {
        use hmac::{Hmac, Mac};
        let mut mac = Hmac::<sha1::Sha1>::new_from_slice(self.secret.as_bytes())
            .expect("hmac takes any key length");
        mac.update(format!("{}{nonce}{endpoint}", self.key).as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    /// `GET /rental?type=active`: rentals on this account still running.
    pub async fn active_rentals(&self) -> Result<Vec<ActiveRental>, MrrError> {
        let endpoint = "/rental";
        let nonce = self.nonce();
        let resp = self
            .http
            .get(format!("{}{endpoint}", self.base))
            .header("Accept", "application/json")
            .header("x-api-key", &self.key)
            .header("x-api-nonce", nonce.to_string())
            .header("x-api-sign", self.sign(nonce, endpoint))
            .query(&[
                ("type", "active"),
                ("algo", self.algo.as_str()),
                ("limit", "100"),
            ])
            .send()
            .await?;
        let status = resp.status();
        let body: Value = match resp.json().await {
            Ok(b) => b,
            Err(_) if !status.is_success() => {
                return Err(MrrError::Status {
                    status,
                    body: String::new(),
                })
            }
            Err(e) => return Err(e.into()),
        };
        parse_rentals(&body)
    }

    /// A signed call to `endpoint` (no query), with a JSON body for PUT;
    /// the answer's `data`.
    async fn call(
        &self,
        method: reqwest::Method,
        endpoint: &str,
        body: Option<Value>,
    ) -> Result<Value, MrrError> {
        let nonce = self.nonce();
        let mut req = self
            .http
            .request(method, format!("{}{endpoint}", self.base))
            .header("Accept", "application/json")
            .header("x-api-key", &self.key)
            .header("x-api-nonce", nonce.to_string())
            .header("x-api-sign", self.sign(nonce, endpoint));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await?;
        let status = resp.status();
        match resp.json::<Value>().await {
            Ok(b) => data_of(b),
            Err(_) if !status.is_success() => Err(MrrError::Status {
                status,
                body: String::new(),
            }),
            Err(e) => Err(e.into()),
        }
    }

    /// `GET /whoami`: what this key may do.
    pub async fn permissions(&self) -> Result<MrrPermissions, MrrError> {
        let d = self.call(reqwest::Method::GET, "/whoami", None).await?;
        let yes = |k: &str| {
            d.pointer(&format!("/permissions/{k}"))
                .and_then(Value::as_str)
                .is_some_and(|v| v.eq_ignore_ascii_case("yes"))
        };
        Ok(MrrPermissions {
            rent: yes("rent"),
            rigs: yes("rigs"),
            withdraw: yes("withdraw"),
        })
    }

    /// `GET /rental/<id>;<id>…/pool`: each rental's pools, by rental id.
    pub async fn rental_pools(
        &self,
        ids: &[String],
    ) -> Result<Vec<(String, Vec<RentalPool>)>, MrrError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let endpoint = format!("/rental/{}/pool", ids.join(";"));
        let d = self.call(reqwest::Method::GET, &endpoint, None).await?;
        Ok(parse_pools(&d))
    }

    /// `PUT /rental/<id>/pool/<priority>`: replace that pool on a rental.
    pub async fn set_rental_pool(&self, id: &str, pool: &RentalPool) -> Result<(), MrrError> {
        let endpoint = format!("/rental/{id}/pool/{}", pool.priority);
        let body = serde_json::json!({
            "host": pool.host,
            "port": pool.port,
            "user": pool.user,
            "pass": pool.pass,
        });
        let d = self
            .call(reqwest::Method::PUT, &endpoint, Some(body))
            .await?;
        // `{ "id", "success" }`, or a list of them.
        let ok = |v: &Value| v.get("success").and_then(Value::as_bool) != Some(false);
        let fine = match &d {
            Value::Array(a) => a.iter().all(ok),
            v => ok(v),
        };
        if fine {
            Ok(())
        } else {
            Err(MrrError::Api(format!("MRR refused the pool change: {d}")))
        }
    }
}

/// One pool on a rental, as `GET /rental/<ids>/pool` lists it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RentalPool {
    /// 0 (first) to 4.
    pub priority: u8,
    /// Host without `stratum+tcp://`.
    pub host: String,
    pub port: u16,
    /// The worker name the rental's rig mines under.
    pub user: String,
    /// The worker password. Never serialized out.
    #[serde(skip_serializing, default)]
    pub pass: String,
}

impl std::fmt::Debug for RentalPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RentalPool")
            .field("priority", &self.priority)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

/// What an API key may do, from `GET /whoami`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct MrrPermissions {
    pub rent: bool,
    pub rigs: bool,
    pub withdraw: bool,
}

/// `data` of a successful answer, else the API's message.
fn data_of(body: Value) -> Result<Value, MrrError> {
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        let msg = body
            .pointer("/data/message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| body.to_string());
        return Err(MrrError::Api(msg));
    }
    Ok(body.get("data").cloned().unwrap_or(Value::Null))
}

fn parse_pools(data: &Value) -> Vec<(String, Vec<RentalPool>)> {
    // One rental answers an object, several a list of them.
    let list = match data {
        Value::Array(a) => a.clone(),
        v => vec![v.clone()],
    };
    list.iter()
        .filter_map(|r| {
            let id = match r.get("rigid").or_else(|| r.get("id"))? {
                Value::String(s) => s.clone(),
                v => v.to_string(),
            };
            let pools = r
                .get("pools")
                .and_then(Value::as_array)
                .map(|ps| {
                    ps.iter()
                        .filter_map(|p| {
                            let text = |k: &str| match p.get(k)? {
                                Value::String(s) => Some(s.trim().to_string()),
                                v @ Value::Number(_) => Some(v.to_string()),
                                _ => None,
                            };
                            Some(RentalPool {
                                priority: text("priority")?.parse().ok()?,
                                host: text("host")?,
                                port: text("port")?.parse().ok()?,
                                user: text("user")?,
                                pass: text("pass").unwrap_or_default(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some((id, pools))
        })
        .collect()
}

fn parse_rentals(body: &Value) -> Result<Vec<ActiveRental>, MrrError> {
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        let msg = body
            .pointer("/data/message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| body.to_string());
        return Err(MrrError::Api(msg));
    }
    let data = body.get("data").cloned().unwrap_or(Value::Null);
    let list = data
        .get("rentals")
        .and_then(Value::as_array)
        .or_else(|| data.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(list.iter().filter_map(normalise_rental).collect())
}

fn normalise_rental(r: &Value) -> Option<ActiveRental> {
    if truthy(r.get("ended")) {
        return None;
    }
    let adv = r.pointer("/hashrate/advertised")?;
    let unit = adv.get("type").and_then(Value::as_str).unwrap_or("th");
    let ths = num(adv.get("hash")?)? * unit_to_ph(unit)? * 1e3;
    let end_unix = r.get("end_unix").and_then(num).or_else(|| {
        // Some records only carry hours left.
        let left = r
            .get("length_left")
            .or_else(|| r.get("remaining"))
            .and_then(num)?;
        let now = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        Some(now + left * 3600.0)
    })?;
    if !ths.is_finite() || ths <= 0.0 {
        return None;
    }
    let id = match r.get("id")? {
        Value::String(s) => s.clone(),
        v => v.to_string(),
    };
    let rig_name = r
        .pointer("/rig/name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    Some(ActiveRental {
        id,
        rig_name,
        ths,
        end_unix,
        sats_per_th: rental_cost(r, ths),
    })
}

#[cfg(test)]
mod tests {

    #[test]
    fn pushed_samples_are_the_latest() {
        let o = MrrOracle::new(4, std::time::Duration::from_secs(600));
        assert!(o.latest().is_none());
        o.push(HashpriceSample::from_sats_per_ths(SystemTime::now(), 2.0));
        assert!(o.latest().is_some());
    }
    use super::*;
    use serde_json::json;

    fn rig(id: u64, price: &str, hash: &str, unit: &str, online: bool, status: &str) -> Value {
        json!({
            "id": id.to_string(),
            "online": online,
            "minhours": "3",
            "status": { "status": status },
            "price": { "BTC": { "enabled": true, "price": price } },
            "hashrate": { "advertised": { "hash": hash, "type": unit } },
        })
    }

    #[test]
    fn floor_skips_offline_rented_and_non_btc_rigs() {
        let mut no_btc = rig(4, "0.00010", "1", "ph", true, "available");
        no_btc["price"]["BTC"]["enabled"] = json!(false);
        let body = json!({
            "success": true,
            "data": { "total": "5", "records": [
                rig(1, "0.00020", "1", "ph", false, "available"),
                rig(2, "0.00030", "1", "ph", true, "rented"),
                no_btc,
                rig(5, "0.00045", "430", "th", true, "available"),
                rig(6, "0.00050", "2", "ph", true, "available"),
            ]}
        });
        let (records, total) = parse_page(&body).unwrap();
        assert_eq!(total, 5);
        let rigs: Vec<Rig> = records.iter().filter_map(normalise_rig).collect();
        let floor = floor_of(rigs, total).unwrap();
        assert_eq!(floor.rigs_seen, 2);
        assert_eq!(floor.floor.id, 5);
        assert!((floor.floor.ph - 0.43).abs() < 1e-12);
        assert_eq!(floor.floor.btc_per_ph_day, 0.00045);
    }

    #[test]
    fn floor_converts_to_hashprice() {
        let floor = floor_of(
            vec![Rig {
                id: 1,
                ph: 0.19,
                btc_per_ph_day: 0.00045,
                min_hours: 24,
            }],
            1,
        )
        .unwrap();
        let s = floor.sample(SystemTime::UNIX_EPOCH);
        assert!((s.btc_per_ph_per_day() - 0.00045).abs() < 1e-12);
        assert!((s.sats_per_ph_per_day() - 45_000.0).abs() < 1e-6);
        // 0.19 PH/s for 24h at the floor.
        assert!((floor.floor.min_rental_btc() - 0.0000855).abs() < 1e-12);
    }

    #[test]
    fn api_error_is_reported() {
        let body = json!({ "success": false, "data": { "message": "Bad type" } });
        assert!(matches!(parse_page(&body), Err(MrrError::Api(m)) if m == "Bad type"));
    }

    #[test]
    fn empty_market_is_no_rigs() {
        assert!(matches!(floor_of(vec![], 0), Err(MrrError::NoRigs)));
    }

    #[test]
    fn parses_active_rentals() {
        let body = json!({"success": true, "data": {"total": "2", "rentals": [
            {"id": "123", "rig": {"name": " S19 "}, "hashrate": {"advertised": {"hash": "0.1", "type": "ph"}}, "end_unix": "1800000000"},
            {"id": 124, "ended": true, "hashrate": {"advertised": {"hash": "90", "type": "th"}}, "end_unix": "1"},
            {"id": 125, "hashrate": {"advertised": {"hash": "500", "type": "gh"}}, "end_unix": 1800003600}
        ]}});
        let r = parse_rentals(&body).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].id, "123");
        assert_eq!(r[0].rig_name, "S19");
        assert!((r[0].ths - 100.0).abs() < 1e-9);
        assert_eq!(r[0].end_unix, 1_800_000_000.0);
        assert_eq!(r[1].id, "125");
        assert!((r[1].ths - 0.5).abs() < 1e-9);
        let err = parse_rentals(&json!({"success": false, "data": {"message": "Bad Nonce"}}));
        assert!(matches!(err, Err(MrrError::Api(m)) if m == "Bad Nonce"));
    }

    #[test]
    fn signs_like_btc_rent() {
        let a = MrrAccount::new("key".into(), "secret".into());
        // python3 -c "import hmac,hashlib;print(hmac.new(b'secret',b'key1/rental',hashlib.sha1).hexdigest())"
        assert_eq!(
            a.sign(1, "/rental"),
            "cf0e9cfe875177e377b41e80640d1ee924806c10"
        );
    }
}

/// The clients against a fake MRR API on loopback.
#[cfg(test)]
mod http_tests {
    use super::super::fake_http::{eventually, json, serve};
    use super::*;
    use serde_json::json as j;

    fn rig(id: u64, price: f64, online: bool) -> Value {
        j!({
            "id": id,
            "online": online,
            "status": { "status": "available" },
            "minhours": "3",
            "price": { "BTC": { "enabled": true, "price": price.to_string() } },
            "hashrate": { "advertised": { "hash": "1", "type": "ph" } },
        })
    }

    fn page(records: Vec<Value>, total: usize) -> Value {
        j!({ "success": true, "data": { "records": records, "total": total.to_string() } })
    }

    #[tokio::test]
    async fn floor_walks_pages_until_an_eligible_rig() {
        // Page one is all offline; page two has the floor.
        let srv = serve(|r| match r.query.get("offset").map(String::as_str) {
            Some("0") => json(page(
                vec![rig(1, 0.00001, false), rig(2, 0.00002, false)],
                4,
            )),
            Some("2") => json(page(vec![rig(3, 0.00004, true), rig(4, 0.00003, true)], 4)),
            _ => (404, "text/plain", "no".into()),
        })
        .await;
        let c = MrrClient::with_base(srv.base.clone(), "sha256ab".into());
        let f = c.fetch_floor().await.unwrap();
        assert_eq!(f.floor.id, 4);
        assert_eq!(f.floor.btc_per_ph_day, 0.00003);
        assert_eq!(f.rigs_seen, 2);
        assert_eq!(f.total_listed, 4);

        let reqs = srv.requests();
        assert_eq!(reqs.len(), 2);
        let q = &reqs[0].query;
        assert_eq!(reqs[0].path, "/rig");
        assert_eq!(q["type"], "sha256ab");
        assert_eq!(q["orderby"], "price");
        assert_eq!(q["orderdir"], "asc");
        assert_eq!(q["hash.type"], "ph");
        assert_eq!(q["count"], PAGE_SIZE.to_string());
        assert_eq!(reqs[1].query["offset"], "2");
    }

    #[tokio::test]
    async fn listing_reads_rpi_lengths_and_converts_to_th() {
        let mut a = rig(1, 0.00005, true);
        a["rpi"] = j!("97.5");
        a["maxhours"] = j!("96");
        a["hashrate"]["advertised"] = j!({ "hash": "0.19", "type": "ph" });
        let mut b = rig(2, 0.0001, true);
        b["rpi"] = j!("new");
        b["minhours"] = j!("6");
        let srv = serve(move |r| match r.query.get("offset").map(String::as_str) {
            Some("0") => json(page(vec![a.clone(), rig(3, 0.00001, false)], 3)),
            Some("2") => json(page(vec![b.clone()], 3)),
            _ => (404, "text/plain", "no".into()),
        })
        .await;
        let c = MrrClient::with_base(srv.base.clone(), "sha256ab".into());
        let l = c.fetch_listing(6, 5).await.unwrap();
        assert_eq!(l.len(), 2);
        assert!((l[0].ths - 190.0).abs() < 1e-9);
        assert!((l[0].sats_per_th_day - 5.0).abs() < 1e-9);
        assert_eq!(l[0].rpi, Some(97.5));
        assert_eq!(l[0].max_hours, 96.0);
        assert_eq!(l[1].rpi, None);
        assert_eq!(l[1].min_hours, 6.0);
        // No maxhours: 24 h.
        assert_eq!(l[1].max_hours, 24.0);
        let reqs = srv.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].query["minhours.max"], "6");
        assert_eq!(reqs[0].query["hash.type"], "ph");
        assert!(!reqs[0].query.contains_key("hash.min"));
    }

    #[tokio::test]
    async fn sized_listing_asks_for_the_size_in_ph() {
        let srv = serve(|_| json(page(vec![rig(1, 0.00001, true)], 1))).await;
        let c = MrrClient::with_base(srv.base.clone(), "sha256ab".into());
        let l = c
            .fetch_listing_sized(6, Some((16.0, 64.0)), 3)
            .await
            .unwrap();
        assert_eq!(l.len(), 1);
        let reqs = srv.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].query["hash.min"], "0.016");
        assert_eq!(reqs[0].query["hash.max"], "0.064");
        assert_eq!(reqs[0].query["hash.type"], "ph");
    }

    #[tokio::test]
    async fn listing_stops_at_pages_and_reports_errors() {
        let srv = serve(|_| json(page(vec![rig(1, 0.00001, true)], 10_000))).await;
        let c = MrrClient::with_base(srv.base.clone(), "sha256ab".into());
        assert_eq!(c.fetch_listing(6, 2).await.unwrap().len(), 2);
        assert_eq!(srv.requests().len(), 2);
        let srv = serve(|_| (503, "text/plain", "down".into())).await;
        let c = MrrClient::with_base(srv.base.clone(), "sha256ab".into());
        assert!(matches!(
            c.fetch_listing(6, 2).await,
            Err(MrrError::Status { .. })
        ));
    }

    #[tokio::test]
    async fn floor_stops_at_the_end_of_the_list() {
        let srv = serve(|_| json(page(vec![rig(1, 0.00001, false)], 1))).await;
        let c = MrrClient::with_base(srv.base.clone(), "sha256".into());
        assert!(matches!(c.fetch_floor().await, Err(MrrError::NoRigs)));
        assert_eq!(srv.requests().len(), 1);

        // An empty page ends the walk too, whatever the total says.
        let srv = serve(|_| json(page(vec![], 500))).await;
        let c = MrrClient::with_base(srv.base.clone(), "sha256".into());
        assert!(matches!(c.fetch_floor().await, Err(MrrError::NoRigs)));
        assert_eq!(srv.requests().len(), 1);
    }

    #[tokio::test]
    async fn floor_gives_up_after_max_pages() {
        let srv = serve(|_| json(page(vec![rig(1, 0.00001, false)], 10_000))).await;
        let c = MrrClient::with_base(srv.base.clone(), "sha256".into());
        assert!(matches!(c.fetch_floor().await, Err(MrrError::NoRigs)));
        assert_eq!(srv.requests().len(), MAX_PAGES);
    }

    #[tokio::test]
    async fn floor_reports_http_api_and_decode_errors() {
        let srv = serve(|_| (503, "text/plain", "down for maintenance".into())).await;
        let c = MrrClient::with_base(srv.base.clone(), "sha256".into());
        match c.fetch_floor().await {
            Err(MrrError::Status { status, body }) => {
                assert_eq!(status.as_u16(), 503);
                assert_eq!(body, "down for maintenance");
            }
            other => panic!("{other:?}"),
        }

        let srv =
            serve(|_| json(j!({ "success": false, "data": { "message": "bad algo" } }))).await;
        let c = MrrClient::with_base(srv.base.clone(), "sha256".into());
        match c.fetch_floor().await {
            Err(MrrError::Api(m)) => assert_eq!(m, "bad algo"),
            other => panic!("{other:?}"),
        }

        let srv = serve(|_| (200, "application/json", "{not json".into())).await;
        let c = MrrClient::with_base(srv.base.clone(), "sha256".into());
        assert!(matches!(c.fetch_floor().await, Err(MrrError::Http(_))));
    }

    #[tokio::test]
    async fn poller_fills_the_oracle_and_survives_errors() {
        let srv = serve(|_| json(page(vec![rig(7, 0.00005, true)], 1))).await;
        let o = MrrOracle::new(8, Duration::from_secs(3600));
        assert!(o.latest().is_none());
        let h = o.spawn_poller(
            MrrClient::with_base(srv.base.clone(), "sha256".into()),
            Duration::from_secs(3600),
        );
        assert!(eventually(|| o.latest().is_some()).await);
        let want = HashpriceSample::from_btc_per_ph_per_day(SystemTime::now(), 0.00005);
        let got = o.sample_at(SystemTime::now()).unwrap();
        assert!(
            (got - want.sats_per_ths).abs() < 1e-9,
            "{got} vs {}",
            want.sats_per_ths
        );
        h.abort();

        // A failing API leaves the oracle empty, and the poller keeps going.
        let srv = serve(|_| (500, "text/plain", "x".into())).await;
        let o = MrrOracle::new(8, Duration::from_secs(3600));
        let h = o.spawn_poller(
            MrrClient::with_base(srv.base.clone(), "sha256".into()),
            Duration::from_millis(20),
        );
        assert!(eventually(|| srv.requests().len() >= 2).await);
        assert!(o.latest().is_none());
        assert!(!h.is_finished());
        h.abort();
    }

    #[tokio::test]
    async fn active_rentals_are_signed_and_parsed() {
        let srv = serve(|_| {
            json(j!({ "success": true, "data": { "rentals": [
                { "id": 11, "rig": { "name": " big rig " }, "end_unix": "2000000000",
                  "hashrate": { "advertised": { "hash": "200", "type": "th" } } },
                { "id": "12", "ended": true, "end_unix": 1,
                  "hashrate": { "advertised": { "hash": "1", "type": "ph" } } },
            ] } }))
        })
        .await;
        let a = MrrAccount::with_base(
            srv.base.clone(),
            "sha256ab".into(),
            "KEY".into(),
            "SECRET".into(),
        );
        let rentals = a.active_rentals().await.unwrap();
        assert_eq!(
            rentals,
            vec![ActiveRental {
                id: "11".into(),
                rig_name: "big rig".into(),
                ths: 200.0,
                end_unix: 2_000_000_000.0,
                sats_per_th: None,
            }]
        );
        let r = &srv.requests()[0];
        assert_eq!(r.path, "/rental");
        assert_eq!(r.query["type"], "active");
        assert_eq!(r.query["algo"], "sha256ab");
        assert_eq!(r.headers["x-api-key"], "KEY");
        let nonce: u64 = r.headers["x-api-nonce"].parse().unwrap();
        assert_eq!(r.headers["x-api-sign"], a.sign(nonce, "/rental"));

        // Each call takes a larger nonce than the last.
        a.active_rentals().await.unwrap();
        let n2: u64 = srv.requests()[1].headers["x-api-nonce"].parse().unwrap();
        assert!(n2 > nonce);
    }

    #[tokio::test]
    async fn rental_pools_are_read_and_set() {
        let srv = serve(|r| match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/whoami") => json(j!({ "success": true, "data": {
                "permissions": { "rent": "yes", "rigs": "no", "withdraw": "no" } } })),
            ("GET", "/rental/7/pool") => json(j!({ "success": true, "data": {
                "rigid": "7", "pools": [
                    { "priority": "0", "host": "mine.example", "port": "3333", "user": "op.mrr", "pass": "pw" },
                    { "priority": 1, "host": "backup.example", "port": 443, "user": "b" },
                    { "priority": "x", "host": "bad", "port": "1", "user": "u" },
                ] } })),
            ("GET", "/rental/7;8/pool") => json(j!({ "success": true, "data": [
                { "rigid": "7", "pools": [] }, { "rigid": 8 } ] })),
            ("PUT", "/rental/7/pool/0") => json(j!({ "success": true, "data": { "id": "7", "success": true } })),
            ("PUT", "/rental/9/pool/0") => json(j!({ "success": true, "data": [{ "id": "9", "success": false }] })),
            _ => json(j!({ "success": false, "data": { "message": "no permission" } })),
        })
        .await;
        let a = MrrAccount::with_base(srv.base.clone(), "sha256".into(), "K".into(), "S".into());
        assert_eq!(
            a.permissions().await.unwrap(),
            MrrPermissions {
                rent: true,
                rigs: false,
                withdraw: false
            }
        );
        assert!(a.rental_pools(&[]).await.unwrap().is_empty());
        let one = a.rental_pools(&["7".into()]).await.unwrap();
        assert_eq!(one.len(), 1);
        let (id, pools) = &one[0];
        assert_eq!(id, "7");
        assert_eq!(pools.len(), 2, "a pool with a bad priority is skipped");
        assert_eq!(
            (
                pools[0].user.as_str(),
                pools[0].pass.as_str(),
                pools[0].port
            ),
            ("op.mrr", "pw", 3333)
        );
        assert_eq!((pools[1].priority, pools[1].pass.as_str()), (1, ""));
        // The password never leaves the mine.
        assert!(!serde_json::to_string(&pools[0]).unwrap().contains("pw"));
        assert!(!format!("{:?}", pools[0]).contains("pw"));
        let two = a.rental_pools(&["7".into(), "8".into()]).await.unwrap();
        assert_eq!(
            two.iter()
                .map(|(i, p)| (i.as_str(), p.len()))
                .collect::<Vec<_>>(),
            vec![("7", 0), ("8", 0)]
        );

        let mut p = pools[0].clone();
        p.user = "op.mrr-7".into();
        a.set_rental_pool("7", &p).await.unwrap();
        let put = srv
            .requests()
            .into_iter()
            .find(|r| r.method == "PUT")
            .unwrap();
        let nonce: u64 = put.headers["x-api-nonce"].parse().unwrap();
        assert_eq!(put.headers["x-api-sign"], a.sign(nonce, "/rental/7/pool/0"));
        let body: Value = serde_json::from_str(&put.body).unwrap();
        assert_eq!(
            body,
            j!({ "host": "mine.example", "port": 3333, "user": "op.mrr-7", "pass": "pw" })
        );
        assert!(matches!(
            a.set_rental_pool("9", &p).await,
            Err(MrrError::Api(_))
        ));
        match a.set_rental_pool("10", &p).await {
            Err(MrrError::Api(m)) => assert_eq!(m, "no permission"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn active_rentals_report_errors() {
        let srv = serve(|_| (401, "text/html", "<h1>nope</h1>".into())).await;
        let a = MrrAccount::with_base(srv.base.clone(), "sha256".into(), "k".into(), "s".into());
        match a.active_rentals().await {
            Err(MrrError::Status { status, .. }) => assert_eq!(status.as_u16(), 401),
            other => panic!("{other:?}"),
        }

        let srv =
            serve(|_| json(j!({ "success": false, "data": { "message": "Invalid API key" } })))
                .await;
        let a = MrrAccount::with_base(srv.base.clone(), "sha256".into(), "k".into(), "s".into());
        match a.active_rentals().await {
            Err(MrrError::Api(m)) => assert_eq!(m, "Invalid API key"),
            other => panic!("{other:?}"),
        }

        let srv = serve(|_| (200, "application/json", "[".into())).await;
        let a = MrrAccount::with_base(srv.base.clone(), "sha256".into(), "k".into(), "s".into());
        assert!(matches!(a.active_rentals().await, Err(MrrError::Http(_))));
    }

    #[test]
    fn rentals_with_hours_left_or_bad_hashrate() {
        let now = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let r = normalise_rental(&j!({
            "id": 5, "length_left": "2",
            "hashrate": { "advertised": { "hash": 1.5, "type": "ph" } },
        }))
        .unwrap();
        assert_eq!(r.ths, 1500.0);
        assert!((r.end_unix - (now + 7200.0)).abs() < 5.0);
        // No end at all, zero hashrate, unknown unit: skipped.
        for bad in [
            j!({ "id": 1, "hashrate": { "advertised": { "hash": 1, "type": "th" } } }),
            j!({ "id": 1, "end_unix": 9, "hashrate": { "advertised": { "hash": 0, "type": "th" } } }),
            j!({ "id": 1, "end_unix": 9, "hashrate": { "advertised": { "hash": 1, "type": "zh" } } }),
        ] {
            assert!(normalise_rental(&bad).is_none(), "{bad}");
        }
        // A bare list in `data` parses too.
        let list = parse_rentals(&j!({ "success": true, "data": [
            { "id": 2, "end_unix": 9, "hashrate": { "advertised": { "hash": 3 } } },
        ] }))
        .unwrap();
        assert_eq!(list[0].ths, 3.0);
    }

    #[test]
    fn rental_cost_from_rate_or_paid() {
        let fee = 1.0 + MRR_RENTER_FEE_BPS / 10_000.0;
        // 0.0005 BTC per PH per day = 50,000 sats / (1,000 TH × 86,400 s).
        let want = 50_000.0 / 1e3 / 86_400.0 * fee;
        let base = |extra: Value| {
            let mut r = j!({ "id": 1, "end_unix": 9,
                "hashrate": { "advertised": { "hash": 100, "type": "th" } } });
            for (k, v) in extra.as_object().unwrap() {
                r[k] = v.clone();
            }
            normalise_rental(&r).unwrap().sats_per_th
        };
        let close = |got: Option<f64>| (got.unwrap() - want).abs() < 1e-12;
        // The rate, in BTC per TH per day.
        assert!(close(base(j!({ "price_converted":
            { "type": "th", "advertised": "0.0000005", "currency": "BTC" } }))));
        // What was paid: 100 TH/s for 2 + 1 hours at that rate.
        let paid = 0.0005 * 0.1 * 3.0 / 24.0;
        assert!(close(base(j!({ "length": "2", "extended": "1",
            "price": { "type": "legacy", "advertised": "1", "paid": paid.to_string(), "currency": "BTC" } }))));
        // A rate with an unknown unit falls back to what was paid.
        assert!(close(base(j!({ "length": 3,
            "price_converted": { "type": "legacy", "advertised": "1" },
            "price": { "paid": paid } }))));
        // Not BTC, nothing paid, or no length: unknown.
        assert_eq!(
            base(j!({ "length": 3, "price": { "paid": paid, "currency": "LTC" } })),
            None
        );
        assert_eq!(base(j!({ "length": 3, "price": { "paid": "0" } })), None);
        assert_eq!(base(j!({ "price": { "paid": paid } })), None);
        assert_eq!(base(j!({})), None);
    }

    #[test]
    fn clients_start_on_the_public_api_and_hide_secrets() {
        let _ = MrrClient::default();
        let a = MrrAccount::new("k".into(), "very-secret".into());
        let shown = format!("{a:?}");
        assert!(shown.contains("MrrAccount") && !shown.contains("very-secret"));
    }
}
