//! Shared mine: miners' offers on the operator's mine.
//!
//! A registered supplier marked `"shared": true` in the supplier registry
//! is a miner in the operator's shared mine: its rigs fill the mine's own
//! orders and it is paid per hash delivered (see
//! [`hashu_proxy::deliveries`]). Here it sets its offer: an ask in sats
//! per EiH and, optionally, the most TiH it wants to sell. What it can
//! sell is capped by its average hashrate × the mine's horizon, minus what
//! it sold and has not delivered ([`hashu_mint::offers`]).
//!
//! - `GET /v1/hashu/offers/{miner}` with header `x-hashu-key` (the
//!   miner's dashboard key): its offer and what it can sell now.
//! - `POST /v1/hashu/offers/{miner}` with the key,
//!   `{ "ask_sats_per_eih": n, "max_tih"?: n | null }` sets it;
//!   `{ "remove": true }` withdraws it.
//!
//! The operator sees every offer at `GET /api/offers` (operator API).
//!
//! **Storage.** Offers and each miner's average live in the ops database
//! (Postgres, `HASHU_OPS_DATABASE_URL`), next to the dashboard's tables,
//! so the mine has one database of its own beside CDK's. Without an ops
//! database there is no shared mine. While the database can't be reached
//! nothing can be offered or sold from offers (the API answers 503 and
//! every offer reads as empty), so nothing is ever sold unrecorded; the
//! next call reconnects. Raw shares stay in the share log.
//!
//! **Selling.** A Lightning quote is filled from the cheapest price up:
//! the mine's own stock at its price, and each miner's ask plus the mine's
//! markup ([`hashu_mint::offers::fill_with_stock`]); the buyer pays one
//! total. Each miner's part is held in `shared_sales` before the invoice
//! is handed out (a quote that can't be held is refused) and marked paid
//! when it is paid in full. What a miner owes is what it sold (paid, or
//! held and unexpired) minus what it delivered since its first sale; that
//! comes off its offer. Quotes are priced from the offers as last read
//! ([`OfferStore::fresh_views`]); none older than [`FRESH_MS`].

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;
use hashu_mint::offers::{self, Offer, OfferView};
use hashu_mint::payment::SaleRecorder;
use hashu_mint::stock::Ewma;
use hashu_proxy::deliveries::MinerDeliveries;
use serde::Serialize;
use serde_json::{json, Value};
use tokio_postgres::Client;

use crate::ops_db::OpsDb;

use crate::checkout::{now_ms, CheckoutState};
use crate::operator::MintControls;

/// Header carrying a miner's dashboard key.
pub const KEY_HEADER: &str = "x-hashu-key";

/// Horizon offers are capped by when the operator has set none, hours.
pub const DEFAULT_HORIZON_HOURS: f64 = 24.0;

/// How often each miner's measured hashrate is folded into its average.
pub const OBSERVE_EVERY: Duration = Duration::from_secs(60);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS shared_offers (
    miner TEXT PRIMARY KEY,
    ask_sats_per_eih BIGINT NOT NULL,
    max_tih BIGINT,
    set_ms BIGINT NOT NULL
);
CREATE TABLE IF NOT EXISTS shared_miner_hashrate (
    miner TEXT PRIMARY KEY,
    ewma_ths DOUBLE PRECISION NOT NULL,
    at_ms BIGINT NOT NULL
);
CREATE TABLE IF NOT EXISTS shared_sales (
    quote_id TEXT NOT NULL,
    miner TEXT NOT NULL,
    tih BIGINT NOT NULL,
    ask_sats_per_eih BIGINT NOT NULL,
    msat BIGINT NOT NULL,
    held_ms BIGINT NOT NULL,
    expires_ms BIGINT NOT NULL,
    paid_ms BIGINT,
    PRIMARY KEY (quote_id, miner)
);
CREATE TABLE IF NOT EXISTS shared_miner_baseline (
    miner TEXT PRIMARY KEY,
    delivered_tih BIGINT NOT NULL
);
";

/// A held quote with no expiry of its own reserves its fills this long.
const DEFAULT_HOLD_MS: u64 = 3_600_000;

/// Offers read longer ago than this aren't sold from: the database may be
/// down.
pub const FRESH_MS: u64 = 3 * 60_000;

fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn to_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

fn ewma_from(ths: Option<f64>, at_ms: Option<i64>) -> Ewma {
    match (ths, at_ms) {
        (Some(t), Some(at)) => Ewma {
            ths: Some(t),
            at_ms: to_u64(at),
        },
        _ => Ewma::default(),
    }
}

/// The shared mine's tables in the ops database.
#[derive(Debug)]
pub struct OfferStore {
    db: OpsDb,
    /// Hashes each miner delivered, for what they still owe.
    deliveries: Arc<MinerDeliveries>,
    /// The offers as last read, and when: what quotes are priced from.
    cache: std::sync::Mutex<Option<(Vec<OfferView>, u64)>>,
    /// Paid quotes not yet marked sold (the database was down).
    unmarked: std::sync::Mutex<Vec<String>>,
}

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One miner's part of a quote, as kept in `shared_sales`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SaleRow {
    pub quote_id: String,
    pub miner: String,
    pub tih: u64,
    pub ask_sats_per_eih: u64,
    pub msat: u64,
    pub held_ms: u64,
    pub paid_ms: Option<u64>,
}

/// What every miner sold from offers and still owes, TiH.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SharedTotals {
    /// Paid, plus held quotes not yet expired.
    pub sold_tih: u64,
    /// Sold and not yet delivered.
    pub owed_tih: u64,
}

impl OfferStore {
    /// A store on the ops database at `url`. Connects on first use, and
    /// again after the connection drops. `deliveries`: what each miner
    /// delivered, which pays off what they sold.
    pub fn new(url: &str, deliveries: Arc<MinerDeliveries>) -> Self {
        Self {
            db: OpsDb::new(url, SCHEMA),
            deliveries,
            cache: Default::default(),
            unmarked: Default::default(),
        }
    }

    /// The offers as last read, if read within [`FRESH_MS`] of `now_ms`.
    pub fn fresh_views(&self, now_ms: u64) -> Option<Vec<OfferView>> {
        lock(&self.cache)
            .as_ref()
            .filter(|(_, at)| now_ms.saturating_sub(*at) <= FRESH_MS)
            .map(|(v, _)| v.clone())
    }

    /// TiH each miner delivered, all time.
    fn delivered_tih(&self) -> std::collections::HashMap<String, u64> {
        self.deliveries
            .totals()
            .into_iter()
            .map(|t| {
                let tih = u64::try_from(t.hashes >> 40).unwrap_or(u64::MAX);
                (t.miner, tih)
            })
            .collect()
    }

    /// Each miner's sales at `now_ms`: `(sold, still owed)` TiH.
    async fn owed(
        &self,
        now_ms: u64,
    ) -> anyhow::Result<std::collections::HashMap<String, (u64, u64)>> {
        let now = to_i64(now_ms);
        let (sales, baselines) = self
            .with(async |c| {
                let sales = c
                    .query(
                        "SELECT miner,
                                COALESCE(SUM(tih) FILTER (WHERE paid_ms IS NOT NULL), 0)::BIGINT,
                                COALESCE(SUM(tih) FILTER (WHERE paid_ms IS NULL AND expires_ms > $1), 0)::BIGINT
                         FROM shared_sales GROUP BY miner",
                        &[&now],
                    )
                    .await?;
                let base = c
                    .query("SELECT miner, delivered_tih FROM shared_miner_baseline", &[])
                    .await?;
                Ok((sales, base))
            })
            .await?;
        let base: std::collections::HashMap<String, u64> = baselines
            .into_iter()
            .map(|r| (r.get(0), to_u64(r.get(1))))
            .collect();
        let delivered = self.delivered_tih();
        Ok(sales
            .into_iter()
            .map(|r| {
                let miner: String = r.get(0);
                let (paid, held) = (to_u64(r.get(1)), to_u64(r.get(2)));
                let since = delivered
                    .get(&miner)
                    .copied()
                    .unwrap_or(0)
                    .saturating_sub(base.get(&miner).copied().unwrap_or(u64::MAX));
                let owed = held.saturating_add(paid.saturating_sub(since));
                (miner, (paid.saturating_add(held), owed))
            })
            .collect())
    }

    /// Every miner's sales together, for the mine's own stock.
    pub async fn totals(&self, now_ms: u64) -> anyhow::Result<SharedTotals> {
        let mut t = SharedTotals::default();
        for (sold, owed) in self.owed(now_ms).await?.into_values() {
            t.sold_tih = t.sold_tih.saturating_add(sold);
            t.owed_tih = t.owed_tih.saturating_add(owed);
        }
        Ok(t)
    }

    /// Hold `fills` for `quote` until `expires_ms`, and take them off the
    /// offers quotes are priced from.
    pub async fn hold(
        &self,
        quote: &str,
        fills: &[offers::Fill],
        now_ms: u64,
        expires_ms: u64,
    ) -> anyhow::Result<()> {
        let rows: Vec<(String, i64, i64, i64)> = fills
            .iter()
            .map(|f| {
                (
                    f.miner.clone(),
                    to_i64(f.tih),
                    to_i64(f.ask_sats_per_eih),
                    to_i64(f.msat),
                )
            })
            .collect();
        let (now, exp) = (to_i64(now_ms), to_i64(expires_ms));
        self.with(async |c| {
            let tx = c.transaction().await?;
            for (miner, tih, ask, msat) in &rows {
                tx.execute(
                    "INSERT INTO shared_sales
                     (quote_id, miner, tih, ask_sats_per_eih, msat, held_ms, expires_ms)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)
                     ON CONFLICT (quote_id, miner) DO NOTHING",
                    &[&quote, miner, tih, ask, msat, &now, &exp],
                )
                .await?;
            }
            tx.commit().await
        })
        .await?;
        if let Some((views, _)) = lock(&self.cache).as_mut() {
            for f in fills {
                if let Some(v) = views.iter_mut().find(|v| v.offer.miner == f.miner) {
                    v.owed_tih = v.owed_tih.saturating_add(f.tih);
                    v.available_tih = v.available_tih.saturating_sub(f.tih);
                }
            }
        }
        Ok(())
    }

    /// Mark `quote`'s held fills sold at `now_ms`. A miner's first sale
    /// notes what it had delivered before, which doesn't pay it off.
    pub async fn mark_paid(&self, quote: &str, now_ms: u64) -> anyhow::Result<()> {
        let delivered = self.delivered_tih();
        let now = to_i64(now_ms);
        self.with(async |c| {
            let tx = c.transaction().await?;
            let miners = tx
                .query(
                    "UPDATE shared_sales SET paid_ms = $2
                     WHERE quote_id = $1 AND paid_ms IS NULL RETURNING miner",
                    &[&quote, &now],
                )
                .await?;
            for r in miners {
                let miner: String = r.get(0);
                let d = to_i64(delivered.get(&miner).copied().unwrap_or(0));
                tx.execute(
                    "INSERT INTO shared_miner_baseline (miner, delivered_tih) VALUES ($1, $2)
                     ON CONFLICT (miner) DO NOTHING",
                    &[&miner, &d],
                )
                .await?;
            }
            tx.commit().await
        })
        .await
    }

    /// Try again to mark paid quotes that couldn't be marked.
    pub async fn retry_unmarked(&self, now_ms: u64) {
        let todo = std::mem::take(&mut *lock(&self.unmarked));
        for q in todo {
            if self.mark_paid(&q, now_ms).await.is_err() {
                lock(&self.unmarked).push(q);
            }
        }
    }

    /// The latest `limit` miners' sales, newest first.
    pub async fn sales(&self, limit: i64) -> anyhow::Result<Vec<SaleRow>> {
        let rows = self
            .with(async |c| {
                c.query(
                    "SELECT quote_id, miner, tih, ask_sats_per_eih, msat, held_ms, paid_ms
                     FROM shared_sales ORDER BY held_ms DESC, quote_id, miner LIMIT $1",
                    &[&limit],
                )
                .await
            })
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| SaleRow {
                quote_id: r.get(0),
                miner: r.get(1),
                tih: to_u64(r.get(2)),
                ask_sats_per_eih: to_u64(r.get(3)),
                msat: to_u64(r.get(4)),
                held_ms: to_u64(r.get(5)),
                paid_ms: r.get::<_, Option<i64>>(6).map(to_u64),
            })
            .collect())
    }

    async fn with<T>(
        &self,
        f: impl AsyncFnOnce(&mut Client) -> Result<T, tokio_postgres::Error>,
    ) -> anyhow::Result<T> {
        self.db.with(f).await
    }

    /// Set (or replace) `miner`'s offer at `now_ms`. Checked first.
    pub async fn set(
        &self,
        miner: &str,
        ask_sats_per_eih: u64,
        max_tih: Option<u64>,
        now_ms: u64,
    ) -> anyhow::Result<Result<Offer, offers::OfferError>> {
        if let Err(e) = offers::validate(miner, ask_sats_per_eih, max_tih) {
            return Ok(Err(e));
        }
        let (ask, max, at) = (
            to_i64(ask_sats_per_eih),
            max_tih.map(to_i64),
            to_i64(now_ms),
        );
        self.with(async |c| {
            c.execute(
                "INSERT INTO shared_offers (miner, ask_sats_per_eih, max_tih, set_ms)
                 VALUES ($1, $2, $3, $4)
                 ON CONFLICT (miner) DO UPDATE
                 SET ask_sats_per_eih = $2, max_tih = $3, set_ms = $4",
                &[&miner, &ask, &max, &at],
            )
            .await
        })
        .await?;
        Ok(Ok(Offer {
            miner: miner.to_string(),
            ask_sats_per_eih,
            max_tih,
            set_ms: now_ms,
        }))
    }

    /// Withdraw `miner`'s offer. Whether there was one.
    pub async fn remove(&self, miner: &str) -> anyhow::Result<bool> {
        let n = self
            .with(async |c| {
                c.execute("DELETE FROM shared_offers WHERE miner = $1", &[&miner])
                    .await
            })
            .await?;
        Ok(n > 0)
    }

    /// Every offer with what it can sell now, cheapest first. Kept as what
    /// quotes are priced from; a failed read clears that, so nothing sells
    /// from offers while the database is down.
    pub async fn views(&self, horizon_hours: f64) -> anyhow::Result<Vec<OfferView>> {
        let now = now_ms();
        let r = self.read_views(horizon_hours, now).await;
        *lock(&self.cache) = r.as_ref().ok().map(|v| (v.clone(), now));
        r
    }

    async fn read_views(&self, horizon_hours: f64, now_ms: u64) -> anyhow::Result<Vec<OfferView>> {
        let owed = self.owed(now_ms).await?;
        let rows = self
            .with(async |c| {
                c.query(
                    "SELECT o.miner, o.ask_sats_per_eih, o.max_tih, o.set_ms,
                            COALESCE(h.ewma_ths, 0)
                     FROM shared_offers o
                     LEFT JOIN shared_miner_hashrate h ON h.miner = o.miner
                     ORDER BY o.ask_sats_per_eih, o.set_ms, o.miner",
                    &[],
                )
                .await
            })
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let o = Offer {
                    miner: r.get(0),
                    ask_sats_per_eih: to_u64(r.get(1)),
                    max_tih: r.get::<_, Option<i64>>(2).map(to_u64),
                    set_ms: to_u64(r.get(3)),
                };
                let owed = owed.get(&o.miner).map_or(0, |(_, o)| *o);
                offers::view(o, r.get(4), horizon_hours, owed)
            })
            .collect())
    }

    /// `miner`'s average hashrate, TH/s (0 before any sample).
    pub async fn average_ths(&self, miner: &str) -> anyhow::Result<f64> {
        let row = self
            .with(async |c| {
                c.query_opt(
                    "SELECT ewma_ths FROM shared_miner_hashrate WHERE miner = $1",
                    &[&miner],
                )
                .await
            })
            .await?;
        Ok(row.map(|r| r.get(0)).unwrap_or(0.0))
    }

    /// Fold in each miner's measured hashrate (`(name, TH/s)`) at
    /// `now_ms`, in one transaction. Miners with an offer but no sample
    /// read as 0 TH/s, so a miner whose rigs are gone stops selling as
    /// the average falls.
    pub async fn observe(
        &self,
        rates_ths: &[(String, f64)],
        horizon_hours: f64,
        now_ms: u64,
    ) -> anyhow::Result<()> {
        self.with(async |c| {
            let tx = c.transaction().await?;
            let mut avgs: std::collections::BTreeMap<String, Ewma> = Default::default();
            for r in tx
                .query(
                    "SELECT o.miner, h.ewma_ths, h.at_ms FROM shared_offers o
                     LEFT JOIN shared_miner_hashrate h ON h.miner = o.miner",
                    &[],
                )
                .await?
            {
                avgs.insert(r.get(0), ewma_from(r.get(1), r.get(2)));
            }
            for (name, _) in rates_ths {
                if !avgs.contains_key(name) {
                    let row = tx
                        .query_opt(
                            "SELECT ewma_ths, at_ms FROM shared_miner_hashrate WHERE miner = $1",
                            &[name],
                        )
                        .await?;
                    let ewma = row
                        .map_or_else(Ewma::default, |r| ewma_from(Some(r.get(0)), Some(r.get(1))));
                    avgs.insert(name.clone(), ewma);
                }
            }
            for (name, mut ewma) in avgs {
                let ths = rates_ths
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map_or(0.0, |(_, t)| *t);
                offers::observe(&mut ewma, ths, horizon_hours, now_ms);
                let at = to_i64(ewma.at_ms);
                tx.execute(
                    "INSERT INTO shared_miner_hashrate (miner, ewma_ths, at_ms) VALUES ($1, $2, $3)
                     ON CONFLICT (miner) DO UPDATE SET ewma_ths = $2, at_ms = $3",
                    &[&name, &ewma.ths(), &at],
                )
                .await?;
            }
            tx.commit().await
        })
        .await
    }
}

/// The horizon offers are capped by: the operator's live horizon, or
/// [`DEFAULT_HORIZON_HOURS`].
pub fn horizon_hours(controls: &MintControls) -> f64 {
    controls
        .capacity
        .live_horizon_hours()
        .unwrap_or(DEFAULT_HORIZON_HOURS)
}

/// Every offer with what it can sell now, cheapest first. `None` without
/// a shared mine; `Err` while the database can't be reached (then
/// nothing sells).
pub async fn views(controls: &MintControls) -> Option<anyhow::Result<Vec<OfferView>>> {
    let store = controls.offers.get()?;
    Some(store.views(horizon_hours(controls)).await)
}

/// `GET /api/offers` (operator): every offer, cheapest first.
pub async fn operator_json(controls: &MintControls) -> Value {
    match views(controls).await {
        None => json!({ "on": false, "offers": [] }),
        Some(Ok(v)) => {
            let sales = match controls.offers.get() {
                Some(s) => s.sales(50).await.unwrap_or_default(),
                None => Vec::new(),
            };
            json!({
                "on": true,
                "horizon_hours": horizon_hours(controls),
                "offers": v,
                "sales": sales,
            })
        }
        Some(Err(e)) => json!({
            "on": true,
            "error": format!("{e:#}"),
            "offers": [],
        }),
    }
}

/// Fold each shared-mine miner's live hashrate into its average, every
/// [`OBSERVE_EVERY`].
pub async fn observe_forever(state: Arc<CheckoutState>) {
    let mut tick = tokio::time::interval(OBSERVE_EVERY);
    loop {
        tick.tick().await;
        observe_once(&state).await;
    }
}

/// One [`observe_forever`] step.
pub async fn observe_once(state: &CheckoutState) {
    let (Some(store), Some(router)) = (state.controls.offers.get(), state.router.get()) else {
        return;
    };
    let rates: Vec<(String, f64)> = router
        .shared_miner_rates()
        .into_iter()
        .map(|(n, hs)| (n, hs / 1e12))
        .collect();
    let horizon = horizon_hours(&state.controls);
    if let Err(e) = store.observe(&rates, horizon, now_ms()).await {
        tracing::warn!(error = %format!("{e:#}"), "shared mine: could not save miner hashrate");
    }
    store.retry_unmarked(now_ms()).await;
    // Re-read what quotes are priced from, and keep the miners' sales out
    // of the mine's own stock.
    let _ = store.views(horizon).await;
    if let Ok(t) = store.totals(now_ms()).await {
        state
            .controls
            .capacity
            .set_shared(t.owed_tih as f64, t.sold_tih as f64);
    }
}

#[async_trait::async_trait]
impl SaleRecorder for OfferStore {
    async fn hold(
        &self,
        quote: &str,
        _amount_tih: u64,
        _price: u64,
        fills: &[offers::Fill],
        expiry: Option<u64>,
    ) -> Result<(), String> {
        let now = now_ms();
        let expires = expiry.map_or(now + DEFAULT_HOLD_MS, |s| s.saturating_mul(1000));
        OfferStore::hold(self, quote, fills, now, expires)
            .await
            .map_err(|e| {
                tracing::warn!(error = %format!("{e:#}"), %quote, "shared mine: could not hold a sale");
                "the shared mine's database is unreachable".to_string()
            })
    }

    async fn paid(&self, quote: &str) {
        if let Err(e) = self.mark_paid(quote, now_ms()).await {
            tracing::warn!(error = %format!("{e:#}"), %quote, "shared mine: could not mark a sale paid; will retry");
            let mut u = lock(&self.unmarked);
            if !u.iter().any(|q| q == quote) {
                u.push(quote.to_string());
            }
        }
    }
}

pub(crate) fn routes() -> axum::Router<Arc<CheckoutState>> {
    axum::Router::new().route("/v1/hashu/offers/{miner}", get(get_offer).post(set_offer))
}

fn unavailable(e: anyhow::Error) -> Response {
    tracing::warn!(error = %format!("{e:#}"), "shared mine: ops database unreachable");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "shared mine database unreachable; try again shortly",
    )
        .into_response()
}

/// The store, if `miner` is a shared-mine miner whose key is in `headers`.
fn authorized<'a>(
    s: &'a CheckoutState,
    miner: &str,
    headers: &HeaderMap,
) -> Result<&'a Arc<OfferStore>, Response> {
    let none = || (StatusCode::SERVICE_UNAVAILABLE, "no shared mine here").into_response();
    let store = s.controls.offers.get().ok_or_else(none)?;
    let router = s.router.get().ok_or_else(none)?;
    let key = headers.get(KEY_HEADER).and_then(|v| v.to_str().ok());
    let reg = router.registry();
    if !reg.is_shared(miner) || !reg.check_key(miner, key) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "not a shared mine miner, or wrong key",
        )
            .into_response());
    }
    Ok(store)
}

async fn miner_json(s: &CheckoutState, miner: &str) -> Result<Value, Response> {
    let view = match views(&s.controls).await {
        Some(Ok(v)) => v.into_iter().find(|v| v.offer.miner == miner),
        Some(Err(e)) => return Err(unavailable(e)),
        None => None,
    };
    Ok(json!({
        "miner": miner,
        "horizon_hours": horizon_hours(&s.controls),
        "offer": view,
    }))
}

async fn get_offer(
    State(s): State<Arc<CheckoutState>>,
    Path(miner): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authorized(&s, &miner, &headers) {
        return r;
    }
    match miner_json(&s, &miner).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

async fn set_offer(
    State(s): State<Arc<CheckoutState>>,
    Path(miner): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let store = match authorized(&s, &miner, &headers) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let bad = |m: &str| (StatusCode::BAD_REQUEST, m.to_string()).into_response();
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return bad("body must be JSON");
    };
    if v.get("remove").and_then(Value::as_bool) == Some(true) {
        if let Err(e) = store.remove(&miner).await {
            return unavailable(e);
        }
        tracing::info!(%miner, "shared mine offer withdrawn");
    } else {
        let Some(ask) = v.get("ask_sats_per_eih").and_then(Value::as_u64) else {
            return bad("ask_sats_per_eih must be a whole number of sats");
        };
        let max = match v.get("max_tih") {
            None | Some(Value::Null) => None,
            Some(m) => match m.as_u64() {
                Some(m) => Some(m),
                None => return bad("max_tih must be a whole number of TiH or null"),
            },
        };
        match store.set(&miner, ask, max, now_ms()).await {
            Ok(Ok(_)) => tracing::info!(%miner, ask, ?max, "shared mine offer set"),
            Ok(Err(e)) => return bad(&e.to_string()),
            Err(e) => return unavailable(e),
        }
    }
    match miner_json(&s, &miner).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::ops_db::fresh_test_db as fresh_db;

    fn fill(miner: &str, tih: u64) -> offers::Fill {
        offers::Fill {
            miner: miner.into(),
            tih,
            ask_sats_per_eih: 600,
            msat: hashu_core::denom::msat_for_tih_at_sats_per_eih(tih, 600).unwrap(),
        }
    }

    fn rid(n: u8) -> hashu_core::redemption::RedemptionId {
        hashu_core::redemption::RedemptionId::from_bytes([n; 16])
    }

    /// Sales are held, then sold; holds expire; deliveries since the
    /// first sale pay them off; nothing sells from stale offers.
    #[tokio::test]
    async fn sales_are_held_sold_and_paid_off_by_deliveries() {
        let Some(url) = fresh_db("shared_sales").await else {
            return;
        };
        let deliveries = Arc::new(MinerDeliveries::new());
        // Delivered before any sale: doesn't pay a sale off.
        deliveries.record("alice", rid(1), 50u128 << 40);
        let s = OfferStore::new(&url, deliveries.clone());
        s.set("alice", 600, Some(1_000), 1).await.unwrap().unwrap();
        s.observe(&[("alice".into(), 100.0)], 24.0, 0)
            .await
            .unwrap();
        assert!(s.fresh_views(now_ms()).is_none(), "not read yet");
        let v = s.views(24.0).await.unwrap();
        assert_eq!(v[0].available_tih, 1_000);
        let t = now_ms();
        assert_eq!(s.fresh_views(t).unwrap()[0].available_tih, 1_000);
        assert!(s.fresh_views(t + FRESH_MS + 1).is_none());

        // Held: off the offer at once, and in the database.
        s.hold("q1", &[fill("alice", 300)], t, t + 60_000)
            .await
            .unwrap();
        assert_eq!(s.fresh_views(t).unwrap()[0].available_tih, 700);
        // An expired hold reserves nothing.
        s.hold("q0", &[fill("alice", 999)], t, t - 1).await.unwrap();
        let v = s.views(24.0).await.unwrap();
        assert_eq!((v[0].owed_tih, v[0].available_tih), (300, 700));
        assert_eq!(
            s.totals(now_ms()).await.unwrap(),
            SharedTotals {
                sold_tih: 300,
                owed_tih: 300
            }
        );

        // Paid: sold; marking twice changes nothing.
        s.mark_paid("q1", t).await.unwrap();
        s.mark_paid("q1", t + 5).await.unwrap();
        let sales = s.sales(10).await.unwrap();
        let q1 = sales.iter().find(|r| r.quote_id == "q1").unwrap();
        assert_eq!((q1.tih, q1.paid_ms), (300, Some(t)));
        assert_eq!(s.views(24.0).await.unwrap()[0].owed_tih, 300);
        // Deliveries after the sale pay it off.
        deliveries.record("alice", rid(2), 120u128 << 40);
        let v = s.views(24.0).await.unwrap();
        assert_eq!(v[0].owed_tih, 180);
        deliveries.record("alice", rid(2), 1_000u128 << 40);
        assert_eq!(s.views(24.0).await.unwrap()[0].owed_tih, 0);
        assert_eq!(s.totals(now_ms()).await.unwrap().sold_tih, 300);
    }

    #[tokio::test]
    async fn a_sale_paid_while_the_database_is_down_is_marked_later() {
        let Some(url) = fresh_db("shared_unmarked").await else {
            return;
        };
        let s = OfferStore::new(&url, Default::default());
        let t = now_ms();
        SaleRecorder::hold(&s, "q", 10, 1, &[fill("alice", 10)], Some(t / 1000 + 600))
            .await
            .unwrap();
        let down = OfferStore::new("postgres://hashu:x@127.0.0.1:1/none", Default::default());
        let e = SaleRecorder::hold(&down, "q", 10, 1, &[fill("alice", 10)], None).await;
        assert!(e.unwrap_err().contains("unreachable"));
        SaleRecorder::paid(&down, "q").await;
        SaleRecorder::paid(&down, "q").await;
        assert_eq!(lock(&down.unmarked).len(), 1);
        down.retry_unmarked(t).await;
        assert_eq!(lock(&down.unmarked).len(), 1, "still down: kept");
        // The real store takes it.
        lock(&s.unmarked).push("q".into());
        s.retry_unmarked(t).await;
        assert!(lock(&s.unmarked).is_empty());
        assert!(s.sales(5).await.unwrap()[0].paid_ms.is_some());
        SaleRecorder::paid(&s, "q").await;
    }

    #[tokio::test]
    async fn offers_are_set_replaced_listed_and_removed() {
        let Some(url) = fresh_db("shared_offers").await else {
            return;
        };
        let s = OfferStore::new(&url, Default::default());
        assert!(s.views(24.0).await.unwrap().is_empty());
        s.set("bob", 700, None, 1).await.unwrap().unwrap();
        s.set("alice", 600, Some(5_000), 2).await.unwrap().unwrap();
        s.set("carol", 600, None, 3).await.unwrap().unwrap();
        let names = |v: Vec<OfferView>| v.into_iter().map(|v| v.offer.miner).collect::<Vec<_>>();
        assert_eq!(
            names(s.views(24.0).await.unwrap()),
            ["alice", "carol", "bob"]
        );
        // Replacing moves it to the back of its price.
        s.set("alice", 600, Some(6_000), 4).await.unwrap().unwrap();
        let v = s.views(24.0).await.unwrap();
        assert_eq!(v[0].offer.miner, "carol");
        assert_eq!(v[1].offer.max_tih, Some(6_000));
        // A bad offer is refused before it reaches the database.
        assert_eq!(
            s.set("alice", 0, None, 5).await.unwrap(),
            Err(offers::OfferError::ZeroAsk)
        );
        assert!(s.remove("alice").await.unwrap());
        assert!(!s.remove("alice").await.unwrap());
        assert_eq!(s.views(24.0).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn averages_follow_the_rigs_and_survive_a_restart() {
        let Some(url) = fresh_db("shared_averages").await else {
            return;
        };
        let s = OfferStore::new(&url, Default::default());
        s.set("alice", 600, None, 1).await.unwrap().unwrap();
        s.observe(&[("alice".into(), 2.0), ("bob".into(), 3.0)], 2.0, 0)
            .await
            .unwrap();
        assert_eq!(s.average_ths("bob").await.unwrap(), 3.0);
        // One half-life (horizon / 2 = 1 h) with no rigs halves hers.
        s.observe(&[], 2.0, 3_600_000).await.unwrap();
        assert!((s.average_ths("alice").await.unwrap() - 1.0).abs() < 1e-9);
        // Bob has no offer: sampled again, his average is read back.
        s.observe(&[("bob".into(), 3.0)], 2.0, 3_600_000)
            .await
            .unwrap();
        assert_eq!(s.average_ths("bob").await.unwrap(), 3.0);
        assert_eq!(s.average_ths("nobody").await.unwrap(), 0.0);
        let t = now_ms();
        s.hold("q", &[fill("alice", 100)], t, t + 60_000)
            .await
            .unwrap();
        let v = s.views(24.0).await.unwrap();
        assert_eq!(v[0].owed_tih, 100);
        assert!(v[0].available_tih > 0);

        let again = OfferStore::new(&url, Default::default());
        assert!((again.average_ths("alice").await.unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(again.views(24.0).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unreachable_database_sells_nothing() {
        // Nothing listens on port 1.
        let s = OfferStore::new("postgres://hashu:x@127.0.0.1:1/none", Default::default());
        assert!(s.views(24.0).await.is_err());
        assert!(s.set("alice", 600, None, 1).await.is_err());
        assert!(s.remove("alice").await.is_err());
        assert!(s.observe(&[], 24.0, 1).await.is_err());
        assert!(s.average_ths("alice").await.is_err());
    }
}
