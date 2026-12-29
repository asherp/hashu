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
//! Selling from offers (checkout) is a later step; until then nothing is
//! sold, so nothing is owed.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;
use hashu_mint::offers::{self, Offer, OfferView};
use hashu_mint::stock::Ewma;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio_postgres::{Client, NoTls};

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
";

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
pub struct OfferStore {
    url: String,
    client: Mutex<Option<Client>>,
}

impl std::fmt::Debug for OfferStore {
    // The URL carries the database password: left out.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfferStore").finish_non_exhaustive()
    }
}

impl OfferStore {
    /// A store on the ops database at `url`. Connects on first use, and
    /// again after the connection drops.
    pub fn new(url: &str) -> Self {
        Self {
            url: url.to_string(),
            client: Mutex::new(None),
        }
    }

    async fn connect(&self) -> anyhow::Result<Client> {
        let (client, conn) = tokio_postgres::connect(&self.url, NoTls)
            .await
            .context("connect to the ops database")?;
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                tracing::warn!(error = %e, "shared mine: ops database connection closed");
            }
        });
        client
            .batch_execute(SCHEMA)
            .await
            .context("create shared mine tables")?;
        Ok(client)
    }

    /// Run `f` on a live connection, connecting first if needed. A failed
    /// call drops the connection so the next one reconnects.
    async fn with<T>(
        &self,
        f: impl AsyncFnOnce(&mut Client) -> Result<T, tokio_postgres::Error>,
    ) -> anyhow::Result<T> {
        let mut guard = self.client.lock().await;
        if guard.as_ref().is_none_or(Client::is_closed) {
            *guard = Some(self.connect().await?);
        }
        let Some(c) = guard.as_mut() else {
            anyhow::bail!("no ops database connection");
        };
        match f(c).await {
            Ok(v) => Ok(v),
            Err(e) => {
                *guard = None;
                Err(e).context("ops database")
            }
        }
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

    /// Every offer with what it can sell now, cheapest first. `owed_tih`
    /// says what each miner has sold and not delivered.
    pub async fn views(
        &self,
        horizon_hours: f64,
        owed_tih: impl Fn(&str) -> u64,
    ) -> anyhow::Result<Vec<OfferView>> {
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
                let owed = owed_tih(&o.miner);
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

/// TiH each miner sold and has not delivered. Nothing is sold from
/// offers yet.
fn owed_tih(_miner: &str) -> u64 {
    0
}

/// Every offer with what it can sell now, cheapest first. `None` without
/// a shared mine; `Err` while the database can't be reached (then
/// nothing sells).
pub async fn views(controls: &MintControls) -> Option<anyhow::Result<Vec<OfferView>>> {
    let store = controls.offers.get()?;
    Some(store.views(horizon_hours(controls), owed_tih).await)
}

/// `GET /api/offers` (operator): every offer, cheapest first.
pub async fn operator_json(controls: &MintControls) -> Value {
    match views(controls).await {
        None => json!({ "on": false, "offers": [] }),
        Some(Ok(v)) => json!({
            "on": true,
            "horizon_hours": horizon_hours(controls),
            "offers": v,
        }),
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
    if let Err(e) = store
        .observe(&rates, horizon_hours(&state.controls), now_ms())
        .await
    {
        tracing::warn!(error = %format!("{e:#}"), "shared mine: could not save miner hashrate");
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

    /// A database of its own for one test, on the server that
    /// `HASHU_TEST_OPS_DB` names (CI runs one); `None` skips the test.
    async fn fresh_db(name: &str) -> Option<String> {
        let url = std::env::var("HASHU_TEST_OPS_DB").ok()?;
        let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
        tokio::spawn(conn);
        let db = format!("hashu_test_shared_{name}");
        for sql in [
            format!("DROP DATABASE IF EXISTS {db}"),
            format!("CREATE DATABASE {db}"),
        ] {
            client.batch_execute(&sql).await.unwrap();
        }
        let (base, _) = url.rsplit_once('/').unwrap();
        Some(format!("{base}/{db}"))
    }

    #[tokio::test]
    async fn offers_are_set_replaced_listed_and_removed() {
        let Some(url) = fresh_db("offers").await else {
            return;
        };
        let s = OfferStore::new(&url);
        assert!(s.views(24.0, |_| 0).await.unwrap().is_empty());
        s.set("bob", 700, None, 1).await.unwrap().unwrap();
        s.set("alice", 600, Some(5_000), 2).await.unwrap().unwrap();
        s.set("carol", 600, None, 3).await.unwrap().unwrap();
        let names = |v: Vec<OfferView>| v.into_iter().map(|v| v.offer.miner).collect::<Vec<_>>();
        assert_eq!(
            names(s.views(24.0, |_| 0).await.unwrap()),
            ["alice", "carol", "bob"]
        );
        // Replacing moves it to the back of its price.
        s.set("alice", 600, Some(6_000), 4).await.unwrap().unwrap();
        let v = s.views(24.0, |_| 0).await.unwrap();
        assert_eq!(v[0].offer.miner, "carol");
        assert_eq!(v[1].offer.max_tih, Some(6_000));
        // A bad offer is refused before it reaches the database.
        assert_eq!(
            s.set("alice", 0, None, 5).await.unwrap(),
            Err(offers::OfferError::ZeroAsk)
        );
        assert!(s.remove("alice").await.unwrap());
        assert!(!s.remove("alice").await.unwrap());
        assert_eq!(s.views(24.0, |_| 0).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn averages_follow_the_rigs_and_survive_a_restart() {
        let Some(url) = fresh_db("averages").await else {
            return;
        };
        let s = OfferStore::new(&url);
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
        let v = s.views(24.0, |_| 100).await.unwrap();
        assert_eq!(v[0].owed_tih, 100);
        assert!(v[0].available_tih > 0);

        let again = OfferStore::new(&url);
        assert!((again.average_ths("alice").await.unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(again.views(24.0, |_| 0).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unreachable_database_sells_nothing() {
        // Nothing listens on port 1.
        let s = OfferStore::new("postgres://hashu:x@127.0.0.1:1/none");
        assert!(s.views(24.0, |_| 0).await.is_err());
        assert!(s.set("alice", 600, None, 1).await.is_err());
        assert!(s.remove("alice").await.is_err());
        assert!(s.observe(&[], 24.0, 1).await.is_err());
        assert!(s.average_ths("alice").await.is_err());
    }
}
