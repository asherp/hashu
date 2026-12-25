//! Find a wallet's redemptions again from the secrets of the vouchers it
//! spent on them.
//!
//! A wallet that loses its database keeps its seed, and every voucher
//! secret it made comes from that seed (NUT-13). Restoring from the seed
//! (NUT-09) brings back the unspent vouchers and drops the spent ones; the
//! spent ones are the ones that paid for its redemptions. cdk already files
//! each melted proof under its melt quote, and the quote holds the melt
//! request, whose hash is the redemption id. So nothing new is stored:
//! this route reads what the mint keeps anyway, and it finds redemptions
//! made before it existed.
//!
//! `POST /v1/hashu/redemptions/restore` `{"secrets": [...]}` answers
//! `{"redemptions": [...]}`: each `hashrate` melt whose inputs were all
//! among the secrets, with its quote, request and state.
//!
//! Who can ask: a redemption shows its pool and worker, so the lookup takes
//! secrets, not their public `Y = hash_to_curve(secret)`. `Y` is what a
//! NUT-07 state check sends, and anyone handed a token can compute it. A
//! secret stays between the wallet that made it and the mint it was spent
//! at. And it has to be every input of the melt: someone who once held a
//! token the redeemer spent without swapping knows only part of it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::middleware::from_fn;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Json;
use cdk::mint::{Mint, QuoteId};
use cdk::nuts::{MeltQuoteState, PaymentMethod, PublicKey};
use hashu_core::redemption::RedemptionLedger;
use hashu_mint::melt::{redemption_id_in, METHOD as HASHRATE};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::checkout::{allow_any_origin, preflight};

/// Most secrets one request may carry. A wallet that used every counter
/// of a few busy keysets still fits; it can split the rest.
pub const MAX_SECRETS: usize = 20_000;

/// Longest secret taken (NUT-10 secrets are JSON, still well under this).
const MAX_SECRET_LEN: usize = 1024;

/// What the route reads: one mint's database, the ledger its redemptions
/// are in, and the supplier it belongs to (`None` for the operator's).
pub struct RedemptionRestore {
    mint: Arc<Mint>,
    ledger: Arc<RedemptionLedger>,
    supplier: Option<String>,
    index: Mutex<Index>,
}

/// Which melt quote each spent input went to. Built from the mint's
/// database on first use and topped up with quotes it hasn't read yet:
/// a melt's inputs never change once they are recorded.
#[derive(Default)]
struct Index {
    quote_of: HashMap<PublicKey, QuoteId>,
    inputs: HashMap<QuoteId, usize>,
}

#[derive(Deserialize)]
struct RestoreRequest {
    secrets: Vec<String>,
}

impl RedemptionRestore {
    pub fn new(mint: Arc<Mint>, ledger: Arc<RedemptionLedger>, supplier: Option<String>) -> Self {
        Self {
            mint,
            ledger,
            supplier,
            index: Mutex::new(Index::default()),
        }
    }

    /// The `hashrate` melts whose every input is one of `secrets`, as the
    /// route answers them.
    pub async fn find(&self, secrets: &[String]) -> anyhow::Result<Vec<Value>> {
        let ys: HashSet<PublicKey> = secrets
            .iter()
            .filter_map(|s| cdk::dhke::hash_to_curve(s.as_bytes()).ok())
            .collect();
        let db = self.mint.localstore();
        let quotes = db
            .get_melt_quotes()
            .await
            .map_err(|e| anyhow::anyhow!("read melt quotes: {e}"))?;
        let hashrate = PaymentMethod::Custom(HASHRATE.into());
        let mut index = self.index.lock().await;
        for q in &quotes {
            if q.payment_method != hashrate
                || index.inputs.contains_key(&q.id)
                || !matches!(q.state, MeltQuoteState::Pending | MeltQuoteState::Paid)
            {
                continue;
            }
            let inputs = db
                .get_proof_ys_by_quote_id(&q.id)
                .await
                .map_err(|e| anyhow::anyhow!("read melt inputs: {e}"))?;
            if inputs.is_empty() {
                continue;
            }
            index.inputs.insert(q.id.clone(), inputs.len());
            for y in inputs {
                index.quote_of.insert(y, q.id.clone());
            }
        }
        let mut held: HashMap<&QuoteId, usize> = HashMap::new();
        for y in &ys {
            if let Some(q) = index.quote_of.get(y) {
                *held.entry(q).or_default() += 1;
            }
        }
        let mut out = Vec::new();
        for q in &quotes {
            let Some(n) = held.get(&q.id) else { continue };
            if index.inputs.get(&q.id) != Some(n) {
                continue;
            }
            out.push(self.describe(q));
        }
        out.sort_by_key(|v| v["created_time"].as_u64());
        Ok(out)
    }

    fn describe(&self, q: &cdk::mint::MeltQuote) -> Value {
        let request = q.request.to_string();
        let id = redemption_id_in(self.supplier.as_deref(), &request);
        let r = self.ledger.get(&id);
        json!({
            "redemption": id.to_string(),
            "quote": q.id.to_string(),
            "request": request,
            "unit": q.unit.to_string(),
            "amount": q.amount().value(),
            "fee_reserve": q.fee_reserve().value(),
            "state": q.state,
            "created_time": q.created_time,
            "paid_time": q.paid_time,
            // What the melt charged, once it has ended (the rest came back
            // as change); null while it runs or if the ledger lost it.
            "spent_tih": r.filter(|r| r.is_finished()).map(|r| r.spent_tih()),
        })
    }
}

pub fn router(state: Arc<RedemptionRestore>) -> axum::Router {
    axum::Router::new()
        .route(
            "/v1/hashu/redemptions/restore",
            post(restore)
                .options(preflight)
                .layer(from_fn(allow_any_origin)),
        )
        .with_state(state)
}

fn refuse(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

async fn restore(
    State(s): State<Arc<RedemptionRestore>>,
    body: Result<Json<RestoreRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(req)) = body else {
        return refuse(StatusCode::BAD_REQUEST, "expected {\"secrets\": [...]}");
    };
    if req.secrets.len() > MAX_SECRETS {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "too many secrets");
    }
    if req.secrets.iter().any(|s| s.len() > MAX_SECRET_LEN) {
        return refuse(StatusCode::BAD_REQUEST, "secret too long");
    }
    match s.find(&req.secrets).await {
        Ok(redemptions) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({ "redemptions": redemptions })),
        )
            .into_response(),
        Err(e) => {
            tracing::warn!(error = %e, "redemption restore failed");
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not read redemptions",
            )
        }
    }
}
