//! Put a redemption's change back into the melt quote answer.
//!
//! cdk 0.18.7 signs the change of a custom-method melt (a stopped
//! redemption's undelivered `TiH`) and stores the signatures, but its
//! answer for a custom method never carries them: `check_melt_quote` reads
//! them and then builds the response from the quote alone (`change:
//! None`). A wallet that reads `PAID` without change takes the whole
//! amount as spent and drops its blanks, so the change is lost to it until
//! it restores from its seed.
//!
//! This layer wraps the mint router. For a `PAID` custom-method melt quote
//! answer (`GET /v1/melt/quote/{method}/{id}` and `POST /v1/melt/{method}`)
//! with no `change`, it adds the signatures the mint stored for that quote.
//! Bolt11/bolt12/onchain answers already carry them and pass through.

use std::str::FromStr;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::header::CONTENT_LENGTH;
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use cdk::mint::{Mint, QuoteId};
use serde_json::Value;

/// Melt quote answers are small; anything bigger is passed on untouched.
const MAX_BODY: usize = 256 * 1024;

/// Methods whose answers cdk already fills in.
const KNOWN: [&str; 3] = ["bolt11", "bolt12", "onchain"];

/// The custom method a melt quote request is for, if this is one.
fn custom_melt(method: &Method, path: &str) -> bool {
    let rest = if method == Method::GET {
        path.strip_prefix("/v1/melt/quote/")
    } else if method == Method::POST {
        path.strip_prefix("/v1/melt/")
            .filter(|r| !r.starts_with("quote/") && !r.contains('/'))
    } else {
        None
    };
    match rest.and_then(|r| r.split('/').next()) {
        Some(m) => !m.is_empty() && !KNOWN.contains(&m),
        None => false,
    }
}

/// The answer's quote id when it is `PAID` and has no change.
fn paid_without_change(v: &Value) -> Option<QuoteId> {
    if v["state"].as_str() != Some("PAID") {
        return None;
    }
    if v.get("change").is_some_and(|c| !c.is_null()) {
        return None;
    }
    QuoteId::from_str(v["quote"].as_str()?).ok()
}

/// Axum middleware for a mint router: see the module docs.
pub async fn fill(State(mint): State<Arc<Mint>>, req: Request, next: Next) -> Response {
    if !custom_melt(req.method(), req.uri().path()) {
        return next.run(req).await;
    }
    let resp = next.run(req).await;
    if !resp.status().is_success() {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_BODY).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let Ok(mut v) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let Some(id) = paid_without_change(&v) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let sigs = match mint.localstore().get_blind_signatures_for_quote(&id).await {
        Ok(s) if !s.is_empty() => s,
        Ok(_) => return Response::from_parts(parts, Body::from(bytes)),
        Err(e) => {
            tracing::warn!(quote = %id, error = %e, "could not read melt change");
            return Response::from_parts(parts, Body::from(bytes));
        }
    };
    v["change"] = match serde_json::to_value(&sigs) {
        Ok(c) => c,
        Err(_) => return Response::from_parts(parts, Body::from(bytes)),
    };
    parts.headers.remove(CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(v.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_custom_melt_quote_answers_are_touched() {
        let get = Method::GET;
        let post = Method::POST;
        assert!(custom_melt(&get, "/v1/melt/quote/hashrate/abc"));
        assert!(custom_melt(&post, "/v1/melt/hashrate"));
        assert!(!custom_melt(&get, "/v1/melt/quote/bolt11/abc"));
        assert!(!custom_melt(&post, "/v1/melt/bolt12"));
        assert!(!custom_melt(&post, "/v1/melt/onchain"));
        // Asking for a quote isn't an answer about a melt.
        assert!(!custom_melt(&post, "/v1/melt/quote/hashrate"));
        assert!(!custom_melt(&get, "/v1/melt/quote/"));
        assert!(!custom_melt(&Method::PUT, "/v1/melt/hashrate"));
        assert!(!custom_melt(&get, "/v1/mint/quote/hashrate/abc"));
    }

    #[test]
    fn needs_a_paid_answer_without_change() {
        let id = QuoteId::new();
        let q = id.to_string();
        assert_eq!(
            paid_without_change(&json!({"quote": q, "state": "PAID"})),
            Some(id.clone())
        );
        assert_eq!(
            paid_without_change(&json!({"quote": q, "state": "PAID", "change": null})),
            Some(id)
        );
        assert!(paid_without_change(&json!({"quote": q, "state": "PENDING"})).is_none());
        assert!(paid_without_change(&json!({"quote": q, "state": "PAID", "change": []})).is_none());
        assert!(paid_without_change(&json!({"state": "PAID"})).is_none());
    }
}
