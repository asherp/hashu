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
//! Selling from offers (checkout) is a later step; until then nothing is
//! sold, so nothing is owed.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;
use hashu_mint::offers::{OfferBook, OfferView};
use serde_json::{json, Value};

use crate::checkout::{now_ms, CheckoutState};
use crate::operator::MintControls;

/// Header carrying a miner's dashboard key.
pub const KEY_HEADER: &str = "x-hashu-key";

/// Horizon offers are capped by when the operator has set none, hours.
pub const DEFAULT_HORIZON_HOURS: f64 = 24.0;

/// How often each miner's measured hashrate is folded into its average.
pub const OBSERVE_EVERY: Duration = Duration::from_secs(60);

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

/// Every offer with what it can sell now, cheapest first.
pub fn views(controls: &MintControls) -> Option<Vec<OfferView>> {
    let book = controls.offers.get()?;
    match book.views(horizon_hours(controls), owed_tih) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!("offer book: {e}");
            Some(Vec::new())
        }
    }
}

/// `GET /api/offers` (operator): every offer, cheapest first.
pub fn operator_json(controls: &MintControls) -> Value {
    match views(controls) {
        None => json!({ "on": false, "offers": [] }),
        Some(v) => json!({
            "on": true,
            "horizon_hours": horizon_hours(controls),
            "offers": v,
        }),
    }
}

/// Fold each shared-mine miner's live hashrate into its average, every
/// [`OBSERVE_EVERY`].
pub async fn observe_forever(state: Arc<CheckoutState>) {
    let mut tick = tokio::time::interval(OBSERVE_EVERY);
    loop {
        tick.tick().await;
        observe_once(&state);
    }
}

/// One [`observe_forever`] step.
pub fn observe_once(state: &CheckoutState) {
    let (Some(book), Some(router)) = (state.controls.offers.get(), state.router.get()) else {
        return;
    };
    let rates: Vec<(String, f64)> = router
        .shared_miner_rates()
        .into_iter()
        .map(|(n, hs)| (n, hs / 1e12))
        .collect();
    if let Err(e) = book.observe(&rates, horizon_hours(&state.controls), now_ms()) {
        tracing::warn!("offer book: {e}");
    }
}

pub(crate) fn routes() -> axum::Router<Arc<CheckoutState>> {
    axum::Router::new().route("/v1/hashu/offers/{miner}", get(get_offer).post(set_offer))
}

/// The book, if `miner` is a shared-mine miner whose key is in `headers`.
fn authorized<'a>(
    s: &'a CheckoutState,
    miner: &str,
    headers: &HeaderMap,
) -> Result<&'a Arc<OfferBook>, Response> {
    let Some(book) = s.controls.offers.get() else {
        return Err((StatusCode::SERVICE_UNAVAILABLE, "no shared mine here").into_response());
    };
    let Some(router) = s.router.get() else {
        return Err((StatusCode::SERVICE_UNAVAILABLE, "no shared mine here").into_response());
    };
    let key = headers.get(KEY_HEADER).and_then(|v| v.to_str().ok());
    let reg = router.registry();
    if !reg.is_shared(miner) || !reg.check_key(miner, key) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "not a shared mine miner, or wrong key",
        )
            .into_response());
    }
    Ok(book)
}

fn miner_json(s: &CheckoutState, miner: &str) -> Value {
    let view = views(&s.controls)
        .unwrap_or_default()
        .into_iter()
        .find(|v| v.offer.miner == miner);
    json!({
        "miner": miner,
        "horizon_hours": horizon_hours(&s.controls),
        "offer": view,
    })
}

async fn get_offer(
    State(s): State<Arc<CheckoutState>>,
    Path(miner): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authorized(&s, &miner, &headers) {
        return r;
    }
    Json(miner_json(&s, &miner)).into_response()
}

async fn set_offer(
    State(s): State<Arc<CheckoutState>>,
    Path(miner): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let book = match authorized(&s, &miner, &headers) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let bad = |m: &str| (StatusCode::BAD_REQUEST, m.to_string()).into_response();
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return bad("body must be JSON");
    };
    if v.get("remove").and_then(Value::as_bool) == Some(true) {
        if let Err(e) = book.remove(&miner) {
            return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
        }
        tracing::info!(%miner, "shared mine offer withdrawn");
        return Json(miner_json(&s, &miner)).into_response();
    }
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
    match book.set(&miner, ask, max, now_ms()) {
        Ok(_) => {
            tracing::info!(%miner, ask, ?max, "shared mine offer set");
            Json(miner_json(&s, &miner)).into_response()
        }
        Err(hashu_mint::offers::OfferError::Db(e)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, e).into_response()
        }
        Err(e) => bad(&e.to_string()),
    }
}
