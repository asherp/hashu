//! Buy TiH with sat ecash from a mint the operator trusts.
//!
//! The same purchase a sat redemption request makes (see
//! [`crate::redeem_request`]), without the redemption: the wallet gets the
//! TiH back. Two calls, so the price is fixed before the wallet splits off
//! exactly the sats to send:
//!
//! 1. `POST /checkout/api/sats/quote` `{ amount_tih }` answers
//!    `{ quote, amount_tih, amount_sats, mints, held, expires_ms }`.
//! 2. `POST /checkout/api/sats/pay` `{ quote, mint, proofs }` answers
//!    `{ token, amount_tih, amount_sats, mint }`, the TiH as a token.
//!
//! `GET /checkout/api/sats/quote/{quote}` says whether it is paid, with the
//! token again once it is, so a lost answer loses nothing.
//!
//! When the operator set a batch melt threshold (`held`: true) the mine
//! keeps the sats and melts them later with others (see
//! [`crate::sat_mints`]): the price is the Lightning invoice's sats, no
//! fee on top. Otherwise each payment melts at once and the price carries
//! the paying mint's fee reserve, as for a redemption request. Every
//! refusal before the sats are taken leaves them unspent. Hashu never pays
//! sats out.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::middleware::from_fn;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use cdk::mint_url::MintUrl;
use cdk::nuts::{CurrencyUnit, Proofs, Token};
use hashu_mint::capacity::MIN_PURCHASE_TIH;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::checkout::{allow_any_origin, err, now_ms, preflight, CheckoutState};
use crate::redeem_request::{pay_sats, sat_purchase, PayFail, SatPay};

/// How long a quote stays payable (and a paid one's token stays here).
pub const QUOTE_TTL_MS: u64 = 10 * 60 * 1000;

/// Most quotes kept at once; the oldest go first.
pub const MAX_QUOTES: usize = 10_000;

#[derive(Debug, Clone)]
enum Stage {
    Unpaid,
    Paying,
    Paid(Value),
}

#[derive(Debug, Clone)]
struct Quote {
    created_ms: u64,
    sat: SatPay,
    stage: Stage,
}

impl Quote {
    fn live(&self, now: u64) -> bool {
        matches!(self.stage, Stage::Paying) || now.saturating_sub(self.created_ms) < QUOTE_TTL_MS
    }
}

/// Open sat purchases, by quote id.
#[derive(Debug, Default)]
pub struct QuoteBook(Mutex<HashMap<String, Quote>>);

impl QuoteBook {
    fn insert(&self, id: String, sat: SatPay) {
        let mut m = self.0.lock().unwrap();
        let now = now_ms();
        m.retain(|_, q| q.live(now));
        while m.len() >= MAX_QUOTES {
            let Some(oldest) = m
                .iter()
                .filter(|(_, q)| !matches!(q.stage, Stage::Paying))
                .min_by_key(|(_, q)| q.created_ms)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            m.remove(&oldest);
        }
        m.insert(
            id,
            Quote {
                created_ms: now,
                sat,
                stage: Stage::Unpaid,
            },
        );
    }

    fn get(&self, id: &str) -> Option<Quote> {
        let m = self.0.lock().unwrap();
        m.get(id).filter(|q| q.live(now_ms())).cloned()
    }

    fn begin_paying(&self, id: &str) -> Result<SatPay, Response> {
        let mut m = self.0.lock().unwrap();
        let Some(q) = m.get_mut(id).filter(|q| q.live(now_ms())) else {
            return Err(not_found());
        };
        match q.stage {
            Stage::Unpaid => {
                q.stage = Stage::Paying;
                Ok(q.sat.clone())
            }
            Stage::Paying => Err(err(
                StatusCode::CONFLICT,
                "This quote is being paid right now. Nothing was spent from this payment.",
            )),
            Stage::Paid(_) => Err(err(
                StatusCode::CONFLICT,
                "This quote is already paid. Nothing was spent from this payment.",
            )),
        }
    }

    fn finish(&self, id: &str, paid: Option<Value>) {
        if let Some(q) = self.0.lock().unwrap().get_mut(id) {
            q.stage = match paid {
                Some(v) => Stage::Paid(v),
                None => Stage::Unpaid,
            };
        }
    }
}

fn not_found() -> Response {
    err(
        StatusCode::NOT_FOUND,
        "no such quote (it may have expired): ask for a new one. Nothing was spent",
    )
}

pub(crate) fn routes() -> axum::Router<Arc<CheckoutState>> {
    axum::Router::new()
        .route("/checkout/api/sats/quote", post(quote).options(preflight))
        .route("/checkout/api/sats/quote/{id}", get(status))
        .route("/checkout/api/sats/pay", post(pay).options(preflight))
        .layer(from_fn(allow_any_origin))
}

/// `POST /checkout/api/sats/quote` `{ amount_tih }`.
async fn quote(State(s): State<Arc<CheckoutState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
    };
    let Some(amount_tih) = v["amount_tih"]
        .as_u64()
        .filter(|a| *a >= MIN_PURCHASE_TIH && *a <= s.max_tih)
    else {
        return err(
            StatusCode::BAD_REQUEST,
            format!("amount_tih must be {MIN_PURCHASE_TIH} to {}", s.max_tih),
        );
    };
    let sat = match sat_purchase(&s, amount_tih).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let id = sat.quote_id.clone();
    let body = json!({
        "quote": id,
        "amount_tih": amount_tih,
        "amount_sats": sat.amount_sats,
        "mints": sat.mints,
        "held": sat.held,
        "expires_ms": now_ms() + QUOTE_TTL_MS,
    });
    s.sat_quotes.insert(id, sat);
    Json(body).into_response()
}

/// `GET /checkout/api/sats/quote/{id}`: unpaid, paying, or paid with the
/// token.
async fn status(State(s): State<Arc<CheckoutState>>, Path(id): Path<String>) -> Response {
    let Some(q) = s.sat_quotes.get(&id) else {
        return not_found();
    };
    match q.stage {
        Stage::Unpaid => Json(json!({ "state": "unpaid", "amount_sats": q.sat.amount_sats })),
        Stage::Paying => Json(json!({ "state": "paying", "amount_sats": q.sat.amount_sats })),
        Stage::Paid(v) => {
            let mut out = json!({ "state": "paid" });
            if let (Some(o), Some(a)) = (v.as_object(), out.as_object_mut()) {
                a.extend(o.clone());
            }
            Json(out)
        }
    }
    .into_response()
}

#[derive(Debug, Deserialize)]
struct Payload {
    quote: String,
    #[serde(default)]
    mint: Option<String>,
    proofs: Proofs,
}

/// `POST /checkout/api/sats/pay` `{ quote, mint, proofs }`.
async fn pay(State(s): State<Arc<CheckoutState>>, body: Bytes) -> Response {
    let p: Payload = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("not a sat payment: {e}")),
    };
    if p.proofs.is_empty() {
        return err(StatusCode::BAD_REQUEST, "the payment holds no proofs");
    }
    let sat = match s.sat_quotes.begin_paying(&p.quote) {
        Ok(sat) => sat,
        Err(r) => return r,
    };
    let result = async {
        let mint = p.mint.clone();
        let proofs = pay_sats(&s, &sat, mint.as_deref(), p.proofs).await?;
        let token = Token::new(
            MintUrl::from_str(&s.public_url).map_err(|e| PayFail {
                response: err(StatusCode::INTERNAL_SERVER_ERROR, e),
                taken: true,
            })?,
            proofs,
            Some(format!("{} TiH bought with sats", sat.amount_tih)),
            CurrencyUnit::Custom("tih".into()),
        )
        .to_string();
        Ok::<Value, PayFail>(json!({
            "token": token,
            "amount_tih": sat.amount_tih,
            "amount_sats": sat.amount_sats,
            "mint": mint,
            "held": sat.held,
        }))
    }
    .await;
    match result {
        Ok(v) => {
            tracing::info!(quote = %p.quote, tih = sat.amount_tih, sats = sat.amount_sats, "TiH bought with sats");
            s.sat_quotes.finish(&p.quote, Some(v.clone()));
            Json(v).into_response()
        }
        Err(PayFail { response: r, taken }) => {
            // Sats taken but no TiH: the quote stays closed (paying again
            // would take sats twice); the operator sorts it out.
            if taken {
                s.sat_quotes.finish(&p.quote, Some(json!({ "error": "the mine took the sats but issued no TiH; ask the operator", "quote": p.quote })));
            } else {
                s.sat_quotes.finish(&p.quote, None);
            }
            r
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn sat() -> SatPay {
        let db = cdk_sqlite::wallet::memory::empty().await.unwrap();
        SatPay {
            wallet: cdk::wallet::Wallet::new(
                "http://127.0.0.1:9",
                CurrencyUnit::Custom("tih".into()),
                Arc::new(db),
                [0u8; 64],
                None,
            )
            .unwrap(),
            quote_id: "q".into(),
            invoice: String::new(),
            amount_tih: 1024,
            amount_sats: 1,
            mints: vec![],
            held: true,
        }
    }

    #[tokio::test]
    async fn a_quote_is_paid_once_and_expires() {
        let book = QuoteBook::default();
        book.insert("a".into(), sat().await);
        assert!(book.begin_paying("a").is_ok());
        assert_eq!(book.begin_paying("a").unwrap_err().status(), 409);
        // A failed payment reopens it; a paid one stays closed.
        book.finish("a", None);
        assert!(book.begin_paying("a").is_ok());
        book.finish("a", Some(json!({ "token": "t" })));
        assert_eq!(book.begin_paying("a").unwrap_err().status(), 409);
        assert!(matches!(book.get("a").unwrap().stage, Stage::Paid(_)));
        assert_eq!(book.begin_paying("b").unwrap_err().status(), 404);
        // Old quotes are gone.
        book.0.lock().unwrap().get_mut("a").unwrap().created_ms = 0;
        assert!(book.get("a").is_none());
        assert_eq!(book.begin_paying("a").unwrap_err().status(), 404);
        // Except one being paid right now.
        book.insert("c".into(), sat().await);
        book.begin_paying("c").unwrap();
        book.0.lock().unwrap().get_mut("c").unwrap().created_ms = 0;
        assert!(book.get("c").is_some());
        book.insert("d".into(), sat().await);
        assert!(book.get("c").is_some());
    }

    #[tokio::test]
    async fn a_full_book_drops_its_oldest_quote() {
        let book = QuoteBook::default();
        let s = sat().await;
        {
            let mut m = book.0.lock().unwrap();
            for i in 0..MAX_QUOTES {
                m.insert(
                    format!("{i}"),
                    Quote {
                        created_ms: now_ms() - MAX_QUOTES as u64 + i as u64,
                        sat: s.clone(),
                        stage: Stage::Unpaid,
                    },
                );
            }
        }
        book.insert("new".into(), s);
        let m = book.0.lock().unwrap();
        assert_eq!(m.len(), MAX_QUOTES);
        assert!(m.contains_key("new") && !m.contains_key("0"));
    }
}
