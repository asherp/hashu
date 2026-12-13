//! Epoch-dated issuance (#126) on the operator's mint and every supplier
//! mint, on with `--epochs` (`HASHU_EPOCHS=true`).
//!
//! - [`run`] reads the chain tip every minute, rotates the TiH keyset at
//!   each difficulty epoch ([`hashu_mint::epoch`]), and sizes the live
//!   stock to what is left of the epoch: live issuance sells only the
//!   current epoch.
//! - [`router`] serves:
//!   - `GET /v1/hashu/epochs`: the current epoch, the next
//!     epochs the seller's horizon reaches, with their capacity and keysets, and which keysets
//!     are dated or perpetual.
//!   - `GET /v1/hashu/epochs/{epoch}/keys`: an epoch's public keys, also
//!     for epochs that have not started (to build outputs and check DLEQ).
//!   - `GET /v1/hashu/epochs/convert/{quote}`: a conversion melt's epoch,
//!     keyset and amount.
//!   - `POST /v1/hashu/epochs/convert/{quote}` `{"outputs": [...]}`: sign
//!     its outputs with that epoch's key.
//!
//!   - `POST /v1/hashu/epochs/{epoch}/mint/quote/{method}`: buy a future
//!     epoch (within the seller's horizon) over a payment rail. Same body and
//!     answer as `POST /v1/mint/quote/{method}`; the quote is checked
//!     against that epoch's capacity instead of the live stock. Pay it and
//!     follow it at the usual `GET /v1/mint/quote/{method}/{quote}`.
//!   - `POST /v1/hashu/epochs/mint/{quote}` `{"outputs": [...]}`: issue a
//!     paid future-epoch quote with that epoch's keyset. The standard
//!     `POST /v1/mint/{method}` refuses such a quote.
//!   - `GET /v1/hashu/epochs/claim/{quote}`: with a designated pool
//!     (#228, [`crate::expired`]), what an `expired` melt's claim is owed;
//!     `POST` hands it over as Cashu tokens of the pool's mint, one per
//!     unit (safe to repeat).
//!
//! Converting: melt the vouchers with method `epoch` and request
//! `{"epoch": "auto" | <n>, "amount_tih": <x>}` (`POST /v1/melt/quote/epoch`
//! then `POST /v1/melt/epoch`), then fetch and sign as above. `auto` goes to
//! the current epoch if it has room, else the next epoch that has; an
//! epoch number within the horizon buys into that epoch.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;
use cdk::cdk_database::MintKeysDatabase;
use cdk::nuts::{BlindedMessage, MeltQuoteState, PaymentMethod};
use cdk::Mint;
use hashu_core::epoch::{start_height, EpochClock, Supply, TARGET_BLOCK_SECS};
use hashu_mint::capacity::{now_ms, CapacityBook};
use hashu_mint::epoch::{conversion_id, public_keyset, Epochs, PlanInput, METHOD};
use hashu_mint::oracle::esplora::EsploraClient;
use hashu_mint::payment::tih_unit;
use serde::Deserialize;
use serde_json::{json, Value};

/// How often the chain tip is read.
const TICK: Duration = Duration::from_secs(60);

pub type KeysDb = Arc<dyn MintKeysDatabase<Err = cdk::cdk_database::Error> + Send + Sync>;

static OPERATOR: OnceLock<Arc<Epochs>> = OnceLock::new();

tokio::task_local! {
    /// Set while a future-epoch quote is created, so the rail's pricer
    /// skips the live-stock check.
    pub static FUTURE_EPOCH_QUOTE: ();
}

/// Make `epochs` the operator mint's, so its obligations count the TiH
/// signed outside cdk.
pub fn set_operator(epochs: Arc<Epochs>) {
    let _ = OPERATOR.set(epochs);
}

/// The operator mint's epochs, when on.
pub fn operator() -> Option<Arc<Epochs>> {
    OPERATOR.get().cloned()
}

/// TiH a mint's epochs signed outside cdk that cdk can now see spent
/// (epochs up to the current one): owed on top of cdk's count.
pub fn outside_cdk(epochs: &Epochs) -> u64 {
    epochs
        .clock()
        .map(|c| epochs.signed_outside_cdk(c.current()))
        .unwrap_or(0)
}

/// What the planner sells against: the live stock's average and the
/// running rentals, and everything owed now.
pub fn plan_inputs(capacity: Arc<CapacityBook>) -> hashu_mint::epoch::PlanInputs {
    Arc::new(move || {
        let now = now_ms();
        let s = capacity.snapshot(now);
        let mut supply = Vec::new();
        if s.live.on {
            supply.push(Supply {
                ths: s.live.stock.ewma_ths,
                hours_left: None,
            });
        }
        for r in s.rentals.iter().filter(|r| r.rental.end_ms > now) {
            supply.push(Supply {
                ths: r.rental.ths,
                hours_left: Some(r.hours_left),
            });
        }
        PlanInput {
            supply,
            carried_tih: s.owed_tih,
            horizon_hours: capacity
                .live_horizon_hours()
                .unwrap_or(hashu_mint::capacity::EPOCH_DEFAULT_HORIZON_HOURS),
        }
    })
}

/// The chain tip as an epoch clock, shared by every mint in the process
/// (the operator's and the supplier mints): one Esplora read a minute.
pub type ClockFeed = tokio::sync::watch::Receiver<Option<EpochClock>>;

/// Read the chain tip from `esplora` every minute into a [`ClockFeed`].
pub fn chain_clock(esplora: EsploraClient) -> ClockFeed {
    let (tx, rx) = tokio::sync::watch::channel(None);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TICK);
        loop {
            tick.tick().await;
            match esplora.tip_height().await {
                Ok(h) => {
                    if tx.send(Some(EpochClock::new(h))).is_err() {
                        return;
                    }
                }
                Err(e) => tracing::warn!(error = %e, "epochs: could not read the chain tip"),
            }
        }
    });
    rx
}

/// Follow the chain: date issuance to the current epoch. `on_tick` gets
/// each clock reading (to size the live stock to the epoch), `on_rotate`
/// runs after the keyset rotated.
pub async fn run(
    epochs: Arc<Epochs>,
    mint: Arc<Mint>,
    keys: KeysDb,
    mut clock: ClockFeed,
    on_tick: Arc<dyn Fn(EpochClock) + Send + Sync>,
    on_rotate: Arc<dyn Fn() + Send + Sync>,
) {
    let mut first = true;
    loop {
        // Wake on a new reading, and at least every minute so a rotation
        // that failed is retried.
        if !first {
            let _ = tokio::time::timeout(TICK, clock.changed()).await;
        }
        first = false;
        let reading = *clock.borrow_and_update();
        if let Some(c) = reading {
            epochs.set_clock(c);
        }
        let Some(now) = epochs.clock() else {
            continue;
        };
        on_tick(now);
        prune_purchases(&epochs, &mint).await;
        match epochs.sync(&mint, keys.as_ref()).await {
            Ok(r) if !r.is_empty() => on_rotate(),
            Ok(_) => {}
            Err(e) => tracing::error!(error = %e, "epochs: keyset sync failed"),
        }
    }
}

/// Drop reservations whose quote expired unpaid (or is gone).
async fn prune_purchases(epochs: &Epochs, mint: &Mint) {
    let purchases = epochs.purchases();
    if purchases.is_empty() {
        return;
    }
    let Ok(quotes) = mint.mint_quotes().await else {
        return;
    };
    let now_s = now_ms() / 1000;
    for (id, p) in purchases {
        let q = quotes.iter().find(|q| q.id.to_string() == id);
        let unpaid =
            q.is_none_or(|q| q.amount_paid().value() == 0 && q.amount_issued().value() == 0);
        if unpaid && p.expiry_s < now_s {
            epochs.drop_purchase(&id);
        }
    }
}

#[derive(Clone)]
struct Ctx {
    epochs: Arc<Epochs>,
    mint: Arc<Mint>,
}

pub fn router(epochs: Arc<Epochs>, mint: Arc<Mint>) -> axum::Router {
    axum::Router::new()
        .route("/v1/hashu/epochs", get(index))
        .route("/v1/hashu/epochs/{epoch}/keys", get(keys))
        .route(
            "/v1/hashu/epochs/convert/{quote}",
            get(conversion).post(sign),
        )
        .route(
            "/v1/hashu/epochs/{epoch}/mint/quote/{method}",
            axum::routing::post(future_quote),
        )
        .route(
            "/v1/hashu/epochs/mint/{quote}",
            axum::routing::post(future_mint),
        )
        .route(
            "/v1/hashu/epochs/claim/{quote}",
            get(claim_status).post(claim_pay),
        )
        .layer(axum::middleware::from_fn(cors))
        .with_state(Ctx { epochs, mint })
}

/// [`cors`] for other `/v1/hashu/*` routers.
pub async fn cors_layer(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    cors(req, next).await
}

/// Let web wallets on another origin (app.hashu.io) call these routes,
/// as cdk does for `/v1/*`: its CORS layer covers only its own routes.
async fn cors(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let res = if req.method() == axum::http::Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    with_cors(res)
}

/// Add the CORS headers cdk puts on its own `/v1/*` answers, for answers
/// made here in its place.
fn with_cors(mut res: Response) -> Response {
    use axum::http::{header, HeaderValue};
    let h = res.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("*"),
    );
    res
}

fn error(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": detail.into() }))).into_response()
}

async fn index(State(c): State<Ctx>) -> Response {
    let Some(clock) = c.epochs.clock() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the epoch clock has not read the chain yet",
        );
    };
    let current = clock.current();
    let now_s = now_ms() / 1000;
    let rows = c.epochs.plan().unwrap_or_default();
    let last = c.epochs.last_epoch().unwrap_or(current);
    let epochs: Vec<Value> = (current..=last)
        .map(|e| {
            let row = rows.iter().find(|r| r.epoch == e);
            json!({
                "epoch": e,
                "start_height": start_height(e),
                "end_height": start_height(e + 1),
                "starts_at": now_s + (clock.hours_until(e) * 3600.0) as u64,
                "keyset_id": c.epochs.keyset_for(e).map(|k| k.id.to_string()),
                "current": e == current,
                "hours_in_window": row.map(|r| r.hours_in_window),
                "capacity_tih": row.map(|r| r.capacity_tih.floor() as u64),
                "owed_tih": row.map(|r| r.owed_tih.ceil() as u64),
                "free_tih": row.map(|r| r.free_tih.floor() as u64),
            })
        })
        .collect();
    let dated = c.epochs.keysets();
    let keysets: serde_json::Map<String, Value> = c
        .mint
        .keysets()
        .keysets
        .into_iter()
        .filter(|k| k.unit == tih_unit())
        .map(|k| {
            let id = k.id.to_string();
            let epoch = dated.get(&id).copied();
            (
                id,
                json!({ "epoch": epoch, "perpetual": epoch.is_none(), "active": k.active }),
            )
        })
        .collect();
    Json(json!({
        "tip_height": clock.tip_height,
        "epoch": current,
        "blocks_left": clock.blocks_left(),
        "ends_at": now_s + clock.blocks_left() * TARGET_BLOCK_SECS,
        "horizon_hours": c.epochs.horizon_hours(),
        "epochs": epochs,
        "keysets": keysets,
        "expired_pool": crate::expired::operator().map(|p| p.summary()),
        "convert": {
            "method": METHOD,
            "request": { "epoch": "auto | <epoch>", "amount_tih": "<TiH>" },
        },
    }))
    .into_response()
}

async fn keys(State(c): State<Ctx>, Path(epoch): Path<u64>) -> Response {
    let Some(clock) = c.epochs.clock() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "epoch clock not ready");
    };
    if epoch > c.epochs.last_epoch().unwrap_or(clock.current()) {
        return error(StatusCode::NOT_FOUND, "epoch beyond the horizon");
    }
    match c.epochs.keyset_for(epoch) {
        Some(k) => {
            let active = Some(epoch == clock.current());
            Json(json!({ "keysets": [public_keyset(&k, active)] })).into_response()
        }
        None => error(StatusCode::NOT_FOUND, "no keyset for that epoch"),
    }
}

/// The conversion behind paid `epoch` melt quote `quote`.
async fn lookup(c: &Ctx, quote: &str) -> Result<(String, hashu_mint::epoch::Conversion), Response> {
    let quotes = c
        .mint
        .melt_quotes()
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let q = quotes
        .into_iter()
        .find(|q| q.id.to_string() == quote)
        .filter(|q| q.payment_method == PaymentMethod::Custom(METHOD.into()))
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "no epoch conversion with that quote"))?;
    if q.state != MeltQuoteState::Paid {
        return Err(error(
            StatusCode::CONFLICT,
            format!("melt the quote first (state {})", q.state),
        ));
    }
    let id = conversion_id(&q.request.to_string());
    let conv = c
        .epochs
        .conversion(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "conversion not recorded"))?;
    Ok((id, conv))
}

async fn conversion(State(c): State<Ctx>, Path(quote): Path<String>) -> Response {
    match lookup(&c, &quote).await {
        Ok((_, conv)) => Json(json!({
            "quote": quote,
            "epoch": conv.epoch,
            "keyset_id": conv.keyset_id,
            "amount_tih": conv.amount_tih,
            "signatures": conv.signatures,
        }))
        .into_response(),
        Err(r) => r,
    }
}

/// The claim an `expired` melt quote made (#228): its id and the pool.
async fn claim_lookup(
    c: &Ctx,
    quote: &str,
) -> Result<(String, Arc<crate::expired::ExpiredPool>), Response> {
    let pool = crate::expired::operator()
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "this mine has no designated pool"))?;
    let quotes = c
        .mint
        .melt_quotes()
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let q = quotes
        .into_iter()
        .find(|q| q.id.to_string() == quote)
        .filter(|q| {
            q.payment_method == PaymentMethod::Custom(hashu_mint::expired_pot::METHOD.into())
        })
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "no claim with that quote"))?;
    if q.state != MeltQuoteState::Paid {
        return Err(error(
            StatusCode::CONFLICT,
            format!("melt the quote first (state {})", q.state),
        ));
    }
    Ok((conversion_id(&q.request.to_string()), pool))
}

fn claim_json(
    quote: &str,
    pool: &crate::expired::ExpiredPool,
    c: &hashu_mint::expired_pot::Claim,
) -> Value {
    json!({
        "quote": quote,
        "mint": pool.config.mint_url,
        "amount_tih": c.amount_tih,
        "share": c.share,
        "tokens": c.tokens,
        "done": c.done(),
    })
}

/// `GET /v1/hashu/epochs/claim/{quote}`: what a claim is owed and the
/// tokens handed over so far.
async fn claim_status(State(c): State<Ctx>, Path(quote): Path<String>) -> Response {
    let (id, pool) = match claim_lookup(&c, &quote).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    match pool.pots.find_claim(&id) {
        Some((_, pot)) => Json(claim_json(&quote, &pool, &pot.claims[&id])).into_response(),
        None => error(StatusCode::NOT_FOUND, "claim not recorded"),
    }
}

/// `POST /v1/hashu/epochs/claim/{quote}`: hand the claim its ehash, as one
/// Cashu token per pool unit. Safe to repeat.
async fn claim_pay(State(c): State<Ctx>, Path(quote): Path<String>) -> Response {
    let (id, pool) = match claim_lookup(&c, &quote).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    match pool.pay_claim(&id).await {
        Ok(claim) => Json(claim_json(&quote, &pool, &claim)).into_response(),
        Err(e) => error(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct SignBody {
    outputs: Vec<BlindedMessage>,
}

async fn sign(
    State(c): State<Ctx>,
    Path(quote): Path<String>,
    Json(body): Json<SignBody>,
) -> Response {
    let (id, _) = match lookup(&c, &quote).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    match c.epochs.sign(&id, &body.outputs) {
        Ok(sigs) => Json(json!({ "signatures": sigs })).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

/// Open a mint quote for a future epoch over rail `method` (`payload` as
/// `POST /v1/mint/quote/{method}` takes it), skipping the live-stock check:
/// the epoch's own capacity is checked by the caller. Its id, payment
/// deadline (unix s) and the rail's answer.
pub(crate) async fn new_future_quote(
    mint: &Mint,
    method: &str,
    payload: Value,
) -> Result<(String, u64, Value), String> {
    use cdk::nuts::{MintQuoteBolt11Request, MintQuoteBolt11Response, MintQuoteCustomRequest};
    FUTURE_EPOCH_QUOTE
        .scope((), async {
            if method == "bolt11" {
                let req: MintQuoteBolt11Request = serde_json::from_value(payload)
                    .map_err(|e| format!("bad bolt11 quote request: {e}"))?;
                let q = mint
                    .get_mint_quote(req.into())
                    .await
                    .map_err(|e| e.to_string())?;
                let r: MintQuoteBolt11Response<cdk::mint::QuoteId> =
                    q.try_into().map_err(|e: cdk::Error| e.to_string())?;
                Ok::<_, String>((
                    r.quote.to_string(),
                    r.expiry.unwrap_or(0),
                    serde_json::to_value(r).unwrap_or_default(),
                ))
            } else {
                let req: MintQuoteCustomRequest = serde_json::from_value(payload)
                    .map_err(|e| format!("bad {method} quote request: {e}"))?;
                let q = mint
                    .get_mint_quote(cdk::mint::MintQuoteRequest::Custom {
                        method: PaymentMethod::Custom(method.to_string()),
                        request: req,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                match q {
                    cdk::mint::MintQuoteResponse::Custom { response, .. } => Ok((
                        response.quote.to_string(),
                        response.expiry.unwrap_or(0),
                        serde_json::to_value(response).unwrap_or_default(),
                    )),
                    _ => Err(format!("unexpected answer for {method}")),
                }
            }
        })
        .await
}

/// `POST /v1/hashu/epochs/{epoch}/mint/quote/{method}`.
async fn future_quote(
    State(c): State<Ctx>,
    Path((epoch, method)): Path<(u64, String)>,
    Json(payload): Json<Value>,
) -> Response {
    let amount = payload["amount"].as_u64().unwrap_or(0);
    if amount == 0 {
        return error(StatusCode::BAD_REQUEST, "amount (TiH) is required");
    }
    if !payload["pubkey"].is_null() {
        return error(
            StatusCode::BAD_REQUEST,
            "future-epoch quotes can't be locked to a key (NUT-20)",
        );
    }
    // Refuse before billing anyone; checked again when reserved.
    if let Err(e) = c.epochs.reserve_check(epoch, amount) {
        return error(StatusCode::CONFLICT, e);
    }
    let created = new_future_quote(&c.mint, &method, payload).await;
    let (id, expiry, body) = match created {
        Ok(v) => v,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    match c.epochs.reserve_purchase(&id, epoch, amount, expiry) {
        Ok(p) => {
            let mut body = body;
            body["epoch"] = json!(epoch);
            body["keyset_id"] = json!(p.dated.keyset_id);
            Json(body).into_response()
        }
        // Someone took the room in between; the quote is never paid.
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}

/// `POST /v1/hashu/epochs/mint/{quote}`: issue a paid future-epoch quote.
async fn future_mint(
    State(c): State<Ctx>,
    Path(quote): Path<String>,
    Json(body): Json<SignBody>,
) -> Response {
    let Some(p) = c.epochs.purchase(&quote) else {
        return error(
            StatusCode::NOT_FOUND,
            "no future-epoch purchase with that quote",
        );
    };
    match issue_purchase(&c.epochs, &c.mint, &quote, &p, &body.outputs).await {
        Ok(sigs) => {
            tracing::info!(quote = %quote, epoch = p.dated.epoch, amount_tih = p.dated.amount_tih, "future epoch issued");
            Json(json!({ "signatures": sigs })).into_response()
        }
        Err((status, e)) => error(status, e),
    }
}

/// Issue paid future-epoch quote `quote` (purchase `p`): sign `outputs`
/// with the epoch's key and mark the quote issued in cdk's database. A
/// retry with the same outputs gets the same signatures.
pub(crate) async fn issue_purchase(
    epochs: &Epochs,
    mint: &Mint,
    quote: &str,
    p: &hashu_mint::epoch::Purchase,
    outputs: &[BlindedMessage],
) -> Result<Vec<cdk::nuts::BlindSignature>, (StatusCode, String)> {
    use cdk::nuts::MintQuoteState;
    let qid = quote
        .parse::<cdk::mint::QuoteId>()
        .map_err(|_| (StatusCode::BAD_REQUEST, "bad quote id".to_string()))?;
    let total: u64 = outputs.iter().map(|o| u64::from(o.amount)).sum();
    let db = mint.localstore();
    let internal = |e: cdk::cdk_database::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let mut tx = db.begin_transaction().await.map_err(internal)?;
    let mut q = tx
        .get_mint_quote(&qid)
        .await
        .map_err(internal)?
        .ok_or((StatusCode::NOT_FOUND, "unknown quote".to_string()))?;
    match q.state() {
        MintQuoteState::Unpaid => {
            return Err((StatusCode::CONFLICT, "the quote is not paid yet".into()))
        }
        MintQuoteState::Issued => {
            // A retry: the same outputs get their signatures back.
            return epochs
                .sign_purchase(quote, outputs, true)
                .map_err(|e| (StatusCode::BAD_REQUEST, e));
        }
        MintQuoteState::Paid => {}
    }
    let mintable = q.amount_mintable().value();
    if total != mintable || total != p.dated.amount_tih {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("outputs add up to {total} TiH; the quote is for {mintable} TiH"),
        ));
    }
    let sigs = epochs
        .sign_purchase(quote, outputs, false)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    q.add_issuance(cdk::Amount::new(total, tih_unit()))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    tx.update_mint_quote(&mut q).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(sigs)
}

/// NUT-00 error code for vouchers dated to an epoch that hasn't started.
/// Hashu's own, among the input errors (11xxx) and outside the keyset
/// range (12xxx): wallets built on cashu-ts read any 12xxx code as "my
/// keysets are stale", reload, retry, and then show their own internal
/// message instead of the mint's. With this code the mint's words reach the
/// user ("Error receiving tokens: These hashes are dated to epoch …").
pub const FUTURE_EPOCH_CODE: u32 = 11099;

/// Whether `/v1/melt/expired` body `v` spends only vouchers of the sealed
/// epoch its quote names, exactly the quote's amount, with no change.
async fn claim_inputs_ok(mint: &Mint, v: &Value) -> Result<(), String> {
    let pool = crate::expired::operator().ok_or("this mine has no designated pool")?;
    let quote = v["quote"].as_str().ok_or("no quote")?;
    let q = mint
        .melt_quotes()
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|q| q.id.to_string() == quote)
        .ok_or("unknown quote")?;
    let req = hashu_mint::expired_pot::ClaimRequest::parse(&q.request.to_string())
        .map_err(|e| e.to_string())?;
    let keyset = pool
        .pots
        .keyset_of(req.epoch)
        .ok_or_else(|| format!("epoch {} has not been mined into the pool", req.epoch))?;
    let inputs = v["inputs"].as_array().ok_or("no inputs")?;
    if inputs
        .iter()
        .any(|p| p["id"].as_str() != Some(keyset.as_str()))
    {
        return Err(format!(
            "a claim on epoch {} spends only that epoch's vouchers (keyset {keyset})",
            req.epoch
        ));
    }
    let total: u64 = inputs.iter().filter_map(|p| p["amount"].as_u64()).sum();
    // A short pot pays full value until its ehash runs out: a claim that
    // takes the last of it may spend more, and the rest comes back 1:1 as
    // change in the current epoch (NUT-08 blank outputs).
    let pot = pool.pots.get(&keyset);
    let takes_the_rest = pot
        .as_ref()
        .is_some_and(|p| p.full_value() && req.amount_tih == p.claimable_tih());
    if total != req.amount_tih && !(takes_the_rest && total > req.amount_tih) {
        return Err(format!(
            "the inputs add up to {total} TiH; the claim is for {} TiH (no change is given)",
            req.amount_tih
        ));
    }
    let outputs = v["outputs"].as_array().is_some_and(|o| !o.is_empty());
    if total > req.amount_tih && !outputs {
        return Err(format!(
            "the last {} TiH of ehash leaves {} TiH to come back as change: send blank outputs (NUT-08)",
            req.amount_tih,
            total - req.amount_tih
        ));
    }
    if total == req.amount_tih && outputs {
        return Err("a claim gives no change: send no outputs".into());
    }
    Ok(())
}

/// Melt path that claims a sealed epoch's share of the designated pool's
/// pay (#228): the one way to spend a sealed epoch's vouchers.
pub const CLAIM_PATH: &str = "/v1/melt/expired";

/// Where a conversion between epochs is paid.
pub const CONVERT_PATH: &str = "/v1/melt/epoch";

/// Why inputs from keysets `ids` can't be spent yet, if any of them is
/// dated to an epoch that hasn't started: the earliest such epoch and the
/// message for the wallet.
pub fn future_inputs_refusal<'a>(
    epochs: &Epochs,
    ids: impl IntoIterator<Item = &'a str>,
) -> Option<(u64, String)> {
    let clock = epochs.clock()?;
    let known = epochs.keysets();
    // Keysets cdk already has (current, expired) are fine; only the rest
    // can be future ones, and deriving those is the slow part.
    let unknown: Vec<&str> = ids
        .into_iter()
        .filter(|id| !known.contains_key(*id))
        .collect();
    if unknown.is_empty() {
        return None;
    }
    let epoch = epochs.future_epochs().find(|e| {
        epochs
            .keyset_for(*e)
            .is_some_and(|k| unknown.contains(&k.id.to_string().as_str()))
    })?;
    Some((epoch, future_epoch_message(&clock, epoch)))
}

/// "These hashes are dated to epoch 461, which starts at block 929,376
/// (in about 3 days). Keep the token and receive it then."
pub fn future_epoch_message(clock: &EpochClock, epoch: u64) -> String {
    let hours = clock.hours_until(epoch);
    let when = if hours < 1.5 {
        "within the hour".to_string()
    } else if hours < 48.0 {
        format!("in about {} hours", hours.round() as u64)
    } else {
        format!("in about {} days", (hours / 24.0).round() as u64)
    };
    format!(
        "These hashes are dated to epoch {epoch}, which starts at block {} ({when}). \
         Keep the token and receive it then.",
        group_thousands(start_height(epoch))
    )
}

fn group_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// State of [`guard`]: the mint's epochs and the cdk mint whose database
/// records future-epoch swaps.
#[derive(Clone)]
pub struct Guard {
    pub epochs: Arc<Epochs>,
    pub mint: Arc<Mint>,
}

/// A swap that stays inside one future epoch (every input and output names
/// its keyset): the mine checks and signs it itself, since cdk doesn't
/// know that keyset yet, and records it in cdk's database like its own
/// swaps, so the inputs stay spent once the epoch starts and cdk takes
/// over. This is how future vouchers change hands before their epoch:
/// wallets that keep the inputs' keyset for the outputs (Hashu's) can send
/// and receive them; a wallet that asks for the live keyset gets the
/// plain refusal instead. `None` when the request is not such a swap.
async fn future_swap(g: &Guard, v: &Value) -> Option<Response> {
    let ids = |key: &str, field: &str| -> Option<Vec<cdk::nuts::Id>> {
        v[key]
            .as_array()?
            .iter()
            .map(|x| x[field].as_str()?.parse().ok())
            .collect()
    };
    let epoch = g
        .epochs
        .future_swap_epoch(&ids("inputs", "id")?, &ids("outputs", "id")?)?;
    let refuse = |code: u32, detail: String| {
        Some(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "detail": detail, "code": code })),
            )
                .into_response(),
        )
    };
    let request: cdk::nuts::SwapRequest = match serde_json::from_value(v.clone()) {
        Ok(r) => r,
        Err(e) => return refuse(10000, format!("invalid swap request: {e}")),
    };
    let sigs = match g.epochs.swap_future(epoch, &request) {
        Ok(s) => s,
        Err(e) => return refuse(11000, e),
    };
    match record_future_swap(&g.mint, &request, &sigs).await {
        Ok(()) => {
            tracing::info!(
                epoch,
                inputs = request.inputs().len(),
                "swapped vouchers inside a future epoch"
            );
            Some(Json(json!({ "signatures": sigs })).into_response())
        }
        Err((code, detail)) => refuse(code, detail),
    }
}

/// Record a future-epoch swap in cdk's database in one transaction, as
/// cdk records its own: inputs spent, outputs and their signatures stored
/// (so NUT-07 reports the inputs spent and NUT-09 restores the outputs).
/// cdk refuses an input it has already seen, which is the double-spend
/// check, and an output it has already signed.
async fn record_future_swap(
    mint: &Mint,
    request: &cdk::nuts::SwapRequest,
    sigs: &[cdk::nuts::BlindSignature],
) -> Result<(), (u32, String)> {
    use cdk::cdk_database::Error as DbError;
    use cdk_common::mint::{Operation, OperationKind};
    let db_err = |e: DbError| (10000, format!("database: {e}"));
    let total = |a: u64| cdk::Amount::from(a);
    let issued: u64 = request.outputs().iter().map(|o| u64::from(o.amount)).sum();
    let redeemed: u64 = request.inputs().iter().map(|p| u64::from(p.amount)).sum();
    let operation = Operation::new(
        uuid::Uuid::new_v4(),
        OperationKind::Swap,
        total(issued),
        total(redeemed),
        total(redeemed - issued),
        None,
        None,
    );
    let db = mint.localstore();
    let mut tx = db.begin_transaction().await.map_err(db_err)?;
    let mut proofs = match tx
        .add_proofs(request.inputs().clone(), None, &operation)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            let _ = tx.rollback().await;
            return Err(match e {
                DbError::AttemptUpdateSpentProof => (11001, "Token already spent".into()),
                DbError::Duplicate => (11002, "Token is pending".into()),
                e => db_err(e),
            });
        }
    };
    if let Err(e) = Mint::update_proofs_state(&mut tx, &mut proofs, cdk::nuts::State::Spent).await {
        let _ = tx.rollback().await;
        return Err((11001, e.to_string()));
    }
    if let Err(e) = tx
        .add_blinded_messages(None, request.outputs(), &operation)
        .await
    {
        let _ = tx.rollback().await;
        return Err(match e {
            DbError::Duplicate => (11005, "Duplicate outputs".into()),
            e => db_err(e),
        });
    }
    let secrets: Vec<_> = request.outputs().iter().map(|o| o.blinded_secret).collect();
    if let Err(e) = tx.add_blind_signatures(&secrets, sigs, None).await {
        let _ = tx.rollback().await;
        return Err(db_err(e));
    }
    tx.commit().await.map_err(db_err)
}

/// Guard the standard endpoints against what epochs add:
/// - `POST /v1/mint/{method}` for a future-epoch quote: it would sign the
///   live keyset for TiH sold against a later epoch.
/// - `POST /v1/swap` and `POST /v1/melt/{method}` with inputs dated to an
///   epoch that hasn't started: cdk doesn't know that keyset yet and would
///   answer "Unknown Keyset", which wallets misread as stale keysets. Say
///   plainly when the vouchers can be spent instead ([`FUTURE_EPOCH_CODE`]).
pub async fn guard(
    State(g): State<Guard>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let epochs = &g.epochs;
    let path = req.uri().path();
    let post = req.method() == axum::http::Method::POST;
    let is_mint = post && path.starts_with("/v1/mint/") && !path.starts_with("/v1/mint/quote");
    let spends = post
        && (path == "/v1/swap"
            || (path.starts_with("/v1/melt/") && !path.starts_with("/v1/melt/quote")));
    let check_mint = is_mint && !epochs.purchases().is_empty();
    if !check_mint && !spends {
        return next.run(req).await;
    }
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1 << 20).await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "request too large");
    };
    if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
        if check_mint {
            let mut ids: Vec<&str> = v["quote"].as_str().into_iter().collect();
            if let Some(qs) = v["quotes"].as_array() {
                ids.extend(
                    qs.iter()
                        .filter_map(|q| q.as_str().or_else(|| q["quote"].as_str())),
                );
            }
            if let Some(id) = ids.into_iter().find(|id| epochs.purchase(id).is_some()) {
                return with_cors(error(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "quote {id} buys a future epoch; issue it at /v1/hashu/epochs/mint/{id}"
                    ),
                ));
            }
        }
        if spends {
            let mut ids: Vec<&str> = v["inputs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["id"].as_str())
                .collect();
            ids.sort_unstable();
            ids.dedup();
            if parts.uri.path() == "/v1/swap" {
                if let Some(res) = future_swap(&g, &v).await {
                    return with_cors(res);
                }
            }
            // A sealed epoch's vouchers are the designated pool's work now
            // (#228): only a claim spends them, all of one epoch, no change.
            if parts.uri.path() == CLAIM_PATH {
                if let Err(detail) = claim_inputs_ok(&g.mint, &v).await {
                    return with_cors(
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "detail": detail, "code": crate::expired::EXPIRED_EPOCH_CODE })),
                        )
                            .into_response(),
                    );
                }
            } else if !(parts.uri.path() == CONVERT_PATH
                && crate::expired::rolling_forward(ids.iter().copied()))
            {
                // A short pot whose ehash ran out rolls its vouchers forward
                // 1:1: only a conversion spends them then.
                if let Some((epoch, detail)) = crate::expired::sealed_refusal(ids.iter().copied()) {
                    tracing::debug!(epoch, path = %parts.uri.path(), "refused sealed-epoch inputs");
                    return with_cors(
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "detail": detail, "code": crate::expired::EXPIRED_EPOCH_CODE })),
                        )
                            .into_response(),
                    );
                }
            }
            if let Some((epoch, detail)) = future_inputs_refusal(epochs, ids) {
                tracing::debug!(epoch, path = %parts.uri.path(), "refused future-epoch inputs");
                return with_cors(
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "detail": detail, "code": FUTURE_EPOCH_CODE })),
                    )
                        .into_response(),
                );
            }
        }
    }
    next.run(axum::extract::Request::from_parts(
        parts,
        axum::body::Body::from(bytes),
    ))
    .await
}

/// List the future epochs the horizon reaches as inactive keysets in
/// `GET /v1/keysets`, and serve their keys at `GET /v1/keys/{id}`, so
/// wallets can recognise a future-epoch voucher. cdk itself still does not
/// know them: until their epoch starts the mint swaps them only into the
/// same epoch ([`guard`]) and refuses to redeem them.
pub async fn list_future_keysets(
    State(epochs): State<Arc<Epochs>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if req.method() != axum::http::Method::GET {
        return next.run(req).await;
    }
    let path = req.uri().path().to_string();
    if path != "/v1/keysets" && !path.starts_with("/v1/keys/") {
        // Every other GET passes straight through: this layer wraps the
        // whole mine, and deriving the future keysets on each request made
        // them the mine's main CPU cost (see loadtest/RESULTS.md).
        return next.run(req).await;
    }
    let future: Vec<_> = epochs
        .future_epochs()
        .filter_map(|e| epochs.keyset_for(e))
        .collect();
    if let Some(id) = path.strip_prefix("/v1/keys/") {
        if let Some(k) = future.iter().find(|k| k.id.to_string() == id) {
            return with_cors(
                Json(json!({ "keysets": [public_keyset(k, Some(false))] })).into_response(),
            );
        }
        return next.run(req).await;
    }
    if path != "/v1/keysets" {
        return next.run(req).await;
    }
    let res = next.run(req).await;
    if !res.status().is_success() {
        return res;
    }
    let (parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1 << 22).await else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "keysets");
    };
    let Ok(mut v) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    if let Some(list) = v["keysets"].as_array_mut() {
        for k in &future {
            let id = k.id.to_string();
            if !list.iter().any(|x| x["id"] == id.as_str()) {
                list.push(json!({
                    "id": id,
                    "unit": k.unit.to_string(),
                    "active": false,
                    "input_fee_ppk": k.input_fee_ppk,
                }));
            }
        }
    }
    // Keep cdk's headers (CORS for web wallets) but not its length.
    let mut res = Json(v).into_response();
    *res.status_mut() = parts.status;
    for (name, value) in parts.headers.iter() {
        if name != axum::http::header::CONTENT_LENGTH {
            res.headers_mut().insert(name.clone(), value.clone());
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_sells_against_live_hashrate_and_running_rentals() {
        let book = Arc::new(CapacityBook::new());
        let inputs = plan_inputs(book.clone());
        let empty = inputs();
        assert!(empty.supply.is_empty());
        assert_eq!(
            empty.horizon_hours,
            hashu_mint::capacity::EPOCH_DEFAULT_HORIZON_HOURS
        );
        book.set_live_source(Arc::new(|| 2.0));
        book.set_owed(0.0, 0);
        book.set_sold(0.0);
        book.set_epoch(10, 100.0);
        book.refresh_live(now_ms());
        let end = now_ms() + 3_600_000;
        book.set_manual(vec![
            hashu_mint::capacity::Rental {
                id: "r".into(),
                label: String::new(),
                ths: 5.0,
                end_ms: end,
            },
            // Already over: left out.
            hashu_mint::capacity::Rental {
                id: "old".into(),
                label: String::new(),
                ths: 9.0,
                end_ms: 1,
            },
        ]);
        let p = inputs();
        assert_eq!(p.supply.len(), 2, "live + one running rental");
        assert_eq!(p.supply[0].hours_left, None);
        assert_eq!(p.supply[1].ths, 5.0);
    }

    #[tokio::test]
    async fn the_chain_clock_follows_the_tip_and_survives_errors() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/blocks/tip/height"))
            .respond_with(ResponseTemplate::new(200).set_body_string("20260"))
            .mount(&server)
            .await;
        let mut feed = chain_clock(EsploraClient::with_base(server.uri()));
        tokio::time::timeout(Duration::from_secs(5), feed.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(feed.borrow().unwrap().current(), 10);

        // A failing Esplora is logged; the feed keeps its last reading.
        let down = MockServer::start().await;
        let feed = chain_clock(EsploraClient::with_base(down.uri()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(feed.borrow().is_none());
        drop(feed);
    }

    #[test]
    fn thousands_are_grouped() {
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(999), "999");
        assert_eq!(group_thousands(1_000), "1,000");
        assert_eq!(group_thousands(929_376), "929,376");
        assert_eq!(group_thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn the_message_says_when_the_epoch_starts() {
        // 100 blocks into epoch 10: epoch 11 starts in 1,916 blocks.
        let clock = EpochClock::new(10 * 2016 + 100);
        let m = future_epoch_message(&clock, 11);
        assert!(m.starts_with("These hashes are dated to epoch 11, which starts at block 22,176 (in about 13 days)."), "{m}");
        assert!(m.ends_with("Keep the token and receive it then."), "{m}");
        // Near the boundary: hours, then "within the hour".
        let m = future_epoch_message(&EpochClock::new(11 * 2016 - 20), 11);
        assert!(m.contains("(in about 3 hours)"), "{m}");
        let m = future_epoch_message(&EpochClock::new(11 * 2016 - 2), 11);
        assert!(m.contains("(within the hour)"), "{m}");
    }

    #[test]
    fn only_future_keysets_are_refused() {
        let epochs = Epochs::open(&[7u8; 32], (0..8).map(|i| 1u64 << i).collect(), None).unwrap();
        // No clock yet: nothing to say.
        assert_eq!(future_inputs_refusal(&epochs, ["00ab"]), None);
        epochs.set_clock(EpochClock::new(10 * 2016 + 100));
        // No inputs, or none the mint lacks: nothing refused.
        assert_eq!(future_inputs_refusal(&epochs, []), None);
        assert_eq!(future_inputs_refusal(&epochs, ["00deadbeefdeadbe"]), None);
    }
}
