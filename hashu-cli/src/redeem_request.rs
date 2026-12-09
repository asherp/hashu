//! Redeem from any Cashu wallet by paying a NUT-18 payment request.
//!
//! Stock Cashu wallets (cdk-cli, Cashu.me, …) can't redeem TiH: redemption
//! is the custom `hashrate` melt, and wallets only build melt requests for
//! the methods with a spec (bolt11, bolt12, on-chain). Most of them can pay
//! a NUT-18 payment request, though, so the mine turns a redemption into
//! one:
//!
//! 1. `POST /checkout/api/redeem-request` with the redemption's details
//!    (`{ pool_url, worker_name, worker_password?, fallback_pools?,
//!    amount_tih, outputs?, stop_hash? }`, the same fields as
//!    `POST /checkout/api/redeem` minus the token). The mine keeps them
//!    under a fresh random id and answers with a `creqA…` request for
//!    `amount_tih` TiH from this mine, single use, whose HTTP POST transport
//!    points at `…/redeem-request/{id}/pay`.
//! 2. The person pays it from any wallet that pays requests over HTTP. The
//!    wallet posts the NUT-18 payload `{ id, memo, mint, unit, proofs }`.
//! 3. The mine checks the proofs without spending them and melts them as
//!    hashrate to the stored pool, exactly as the checkout page does with a
//!    pasted token. Change for an early stop is signed on the `outputs`
//!    (NUT-08 blanks) the page made when it asked for the request, so it
//!    stays non-custodial: only the page that holds the blanks' key can
//!    unblind it.
//! 4. `GET /checkout/api/redeem-request/{id}` tells the page the request was
//!    paid and which order it opened.
//!
//! Every refusal at step 3 leaves the proofs unspent, so the paying wallet
//! can reclaim them. Requests live in memory: a restart forgets unpaid ones
//! (the pay endpoint then answers 404 and spends nothing).
//!
//! Other mints: the request lists this mine but marks the list as a
//! preference (`mp: true`), not a rule. A wallet that knows the mine by
//! another URL (an alias, a loopback or LAN address) can then pay; cdk
//! 0.18 wallets refuse a strict list that doesn't name their URL. What
//! decides is the proofs, not the URL: they must be signed by one of this
//! mine's keysets. TiH from another mine is refused before anything is
//! spent, with the mine it came from named. Each mine's TiH are its own
//! rigs' hashes, so this mine can't deliver another's, and Hashu never
//! takes in vouchers it can't redeem itself.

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
use bitcoin::base64::engine::general_purpose::URL_SAFE;
use bitcoin::base64::Engine;
use cdk::mint_url::MintUrl;
use cdk::nuts::{BlindedMessage, CurrencyUnit, Proofs, Token};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::checkout::{
    all_keysets, allow_any_origin, blank_outputs, err, fresh_wallet, inspect_token, now_ms,
    open_redemption, preflight, qr_svg, stop_hash, CheckoutState, RedeemTarget,
};

/// How long an unpaid request stays payable.
pub const REQUEST_TTL_MS: u64 = 24 * 60 * 60 * 1000;

/// Most requests kept at once; the oldest go first.
pub const MAX_REQUESTS: usize = 10_000;

/// Where a request stands.
#[derive(Debug, Clone)]
enum Stage {
    /// Waiting for TiH.
    Unpaid,
    /// A payment is being checked and melted right now.
    Paying,
    /// Paid: the order it opened, as `open_redemption` answered.
    Paid(Value),
}

/// One redemption waiting to be paid.
#[derive(Debug, Clone)]
struct Pending {
    created_ms: u64,
    amount_tih: u64,
    pool_url: String,
    worker: String,
    password: Option<String>,
    fallbacks: Vec<hashu_core::redemption::PoolTarget>,
    blanks: Option<Vec<BlindedMessage>>,
    stop_hash: Option<String>,
    stage: Stage,
}

impl Pending {
    fn target(&self) -> RedeemTarget {
        RedeemTarget {
            pool_url: self.pool_url.clone(),
            worker: self.worker.clone(),
            password: self.password.clone(),
            fallbacks: self.fallbacks.clone(),
        }
    }
}

/// The mine's open redemption requests, by id.
#[derive(Debug, Default)]
pub struct RequestBook(Mutex<HashMap<String, Pending>>);

impl RequestBook {
    fn insert(&self, id: String, p: Pending) {
        let mut m = self.0.lock().unwrap();
        let now = now_ms();
        // Unpaid requests expire; paid ones are kept as long, so the page
        // can still find its order.
        m.retain(|_, r| {
            matches!(r.stage, Stage::Paying) || now.saturating_sub(r.created_ms) < REQUEST_TTL_MS
        });
        while m.len() >= MAX_REQUESTS {
            let Some(oldest) = m
                .iter()
                .filter(|(_, r)| !matches!(r.stage, Stage::Paying))
                .min_by_key(|(_, r)| r.created_ms)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            m.remove(&oldest);
        }
        m.insert(id, p);
    }

    fn get(&self, id: &str) -> Option<Pending> {
        let m = self.0.lock().unwrap();
        m.get(id)
            .filter(|r| {
                !matches!(r.stage, Stage::Unpaid)
                    || now_ms().saturating_sub(r.created_ms) < REQUEST_TTL_MS
            })
            .cloned()
    }

    /// Claim an unpaid request for one payment. `Err` is why not.
    fn begin_paying(&self, id: &str) -> Result<Pending, Response> {
        let mut m = self.0.lock().unwrap();
        let Some(r) = m.get_mut(id) else {
            return Err(not_found());
        };
        match r.stage {
            Stage::Unpaid if now_ms().saturating_sub(r.created_ms) >= REQUEST_TTL_MS => {
                Err(not_found())
            }
            Stage::Unpaid => {
                r.stage = Stage::Paying;
                Ok(r.clone())
            }
            Stage::Paying => Err(err(
                StatusCode::CONFLICT,
                "This request is being paid right now. Nothing was spent from this payment.",
            )),
            Stage::Paid(_) => Err(err(
                StatusCode::CONFLICT,
                "This request is already paid. Nothing was spent from this payment.",
            )),
        }
    }

    fn finish(&self, id: &str, paid: Option<Value>) {
        if let Some(r) = self.0.lock().unwrap().get_mut(id) {
            r.stage = match paid {
                Some(v) => Stage::Paid(v),
                None => Stage::Unpaid,
            };
        }
    }
}

fn not_found() -> Response {
    err(
        StatusCode::NOT_FOUND,
        "No such payment request: it expired, or the mine restarted. Nothing was spent; make a new request.",
    )
}

/// A random request id: 32 lowercase hex characters.
fn new_request_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

fn is_request_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// A NUT-18 transport (`t`): type and target.
#[derive(Serialize)]
struct Transport<'a> {
    t: &'a str,
    a: &'a str,
}

/// A NUT-18 payment request, with only the fields Hashu sets (cdk's own
/// type writes every unset optional field as a CBOR null).
#[derive(Serialize)]
struct Nut18Request<'a> {
    i: &'a str,
    a: u64,
    u: &'a CurrencyUnit,
    s: bool,
    m: &'a [MintUrl],
    /// `m` is a preference: wallets may pay from other mints.
    mp: bool,
    d: &'a str,
    t: Vec<Transport<'a>>,
}

/// `"creqA" + base64_urlsafe(CBOR(request))`.
pub fn encode_request(
    id: &str,
    amount_tih: u64,
    mint: &MintUrl,
    description: &str,
    pay_url: &str,
) -> anyhow::Result<String> {
    let unit = CurrencyUnit::Custom("tih".into());
    let req = Nut18Request {
        i: id,
        a: amount_tih,
        u: &unit,
        s: true,
        m: std::slice::from_ref(mint),
        mp: true,
        d: description,
        t: vec![Transport {
            t: "post",
            a: pay_url,
        }],
    };
    let mut cbor = Vec::new();
    ciborium::into_writer(&req, &mut cbor)?;
    Ok(format!("creqA{}", URL_SAFE.encode(cbor)))
}

pub(crate) fn routes() -> axum::Router<Arc<CheckoutState>> {
    axum::Router::new()
        .route(
            "/checkout/api/redeem-request",
            post(create).options(preflight),
        )
        .route("/checkout/api/redeem-request/{id}", get(status))
        .route(
            "/checkout/api/redeem-request/{id}/pay",
            post(pay).options(preflight),
        )
        .layer(from_fn(allow_any_origin))
}

/// `POST /checkout/api/redeem-request`: store a redemption and answer with
/// the payment request that starts it.
async fn create(State(s): State<Arc<CheckoutState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
    };
    let target = match RedeemTarget::from_json(&v) {
        Ok(t) => t,
        Err(r) => return r,
    };
    if s.encrypted_pools_only {
        for url in
            std::iter::once(&target.pool_url).chain(target.fallbacks.iter().map(|f| &f.pool_url))
        {
            if !hashu_mint::melt::is_encrypted_pool_url(url) {
                return err(
                    StatusCode::BAD_REQUEST,
                    hashu_mint::melt::unencrypted_refusal(url),
                );
            }
        }
    }
    let blanks = match blank_outputs(&v) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let stop_hash = match stop_hash(&v) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let Some(amount_tih) = v["amount_tih"].as_u64().filter(|a| *a > 0) else {
        return err(
            StatusCode::BAD_REQUEST,
            "amount_tih must be a positive whole number of TiH",
        );
    };
    if amount_tih < s.min_redeem_tih {
        return err(
            StatusCode::BAD_REQUEST,
            format!("redeem at least {} TiH", s.min_redeem_tih),
        );
    }
    if amount_tih > s.max_tih {
        return err(
            StatusCode::BAD_REQUEST,
            format!("redeem at most {} TiH at once", s.max_tih),
        );
    }
    let mint = match MintUrl::from_str(&s.public_url) {
        Ok(m) => m,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let id = new_request_id();
    let base = s.public_url.trim_end_matches('/');
    let pay_url = format!("{base}/checkout/api/redeem-request/{id}/pay");
    let description = format!(
        "Redeem {amount_tih} TiH as hashrate to {} as {}",
        target.pool_url, target.worker
    );
    let request = match encode_request(&id, amount_tih, &mint, &description, &pay_url) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    s.redeem_requests.insert(
        id.clone(),
        Pending {
            created_ms: now_ms(),
            amount_tih,
            pool_url: target.pool_url,
            worker: target.worker,
            password: target.password,
            fallbacks: target.fallbacks,
            blanks,
            stop_hash,
            stage: Stage::Unpaid,
        },
    );
    tracing::info!(request = %id, amount_tih, "redemption payment request created");
    Json(json!({
        "id": id,
        "request": request,
        "qr": qr_svg(&request),
        "amount_tih": amount_tih,
        "description": description,
        "pay_url": pay_url,
        "status_url": format!("/checkout/api/redeem-request/{id}"),
        "expires_ms": now_ms() + REQUEST_TTL_MS,
    }))
    .into_response()
}

/// `GET /checkout/api/redeem-request/{id}`: unpaid, or the order it opened.
async fn status(State(s): State<Arc<CheckoutState>>, Path(id): Path<String>) -> Response {
    if !is_request_id(&id) {
        return not_found();
    }
    let Some(r) = s.redeem_requests.get(&id) else {
        return not_found();
    };
    match r.stage {
        Stage::Unpaid => Json(json!({ "state": "unpaid", "amount_tih": r.amount_tih })),
        Stage::Paying => Json(json!({ "state": "paying", "amount_tih": r.amount_tih })),
        Stage::Paid(order) => {
            let mut v = json!({ "state": "paid" });
            if let (Some(o), Some(out)) = (order.as_object(), v.as_object_mut()) {
                out.extend(o.clone());
            }
            Json(v)
        }
    }
    .into_response()
}

/// The NUT-18 payment payload a wallet posts.
#[derive(Debug, Deserialize)]
struct Payload {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    memo: Option<String>,
    #[serde(default)]
    unit: Option<CurrencyUnit>,
    #[serde(default)]
    mint: Option<String>,
    proofs: Proofs,
}

/// `POST /checkout/api/redeem-request/{id}/pay`: the NUT-18 payload. The
/// proofs are checked with the mint and melted as hashrate to the stored
/// pool; any refusal leaves them unspent.
async fn pay(State(s): State<Arc<CheckoutState>>, Path(id): Path<String>, body: Bytes) -> Response {
    if !is_request_id(&id) {
        return not_found();
    }
    let p: Payload = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                format!("not a NUT-18 payment payload: {e}"),
            )
        }
    };
    if p.id.as_deref().is_some_and(|i| i != id) {
        return err(
            StatusCode::BAD_REQUEST,
            "the payload's id is for another payment request",
        );
    }
    if let Some(u) = &p.unit {
        if !matches!(u, CurrencyUnit::Custom(u) if u.eq_ignore_ascii_case("tih")) {
            return err(
                StatusCode::BAD_REQUEST,
                format!("this request asks for TiH, not {u}"),
            );
        }
    }
    if p.proofs.is_empty() {
        return err(StatusCode::BAD_REQUEST, "the payment holds no proofs");
    }
    // Vouchers dated to an epoch that hasn't started: the plain refusal.
    if let Some(e) = &s.epochs {
        let ids: Vec<String> = p.proofs.iter().map(|x| x.keyset_id.to_string()).collect();
        if let Some((_, msg)) =
            crate::epochs::future_inputs_refusal(e, ids.iter().map(String::as_str))
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": msg, "detail": msg, "code": crate::epochs::FUTURE_EPOCH_CODE })),
            )
                .into_response();
        }
    }
    let pending = match s.redeem_requests.begin_paying(&id) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let result = settle(&s, &pending, p).await;
    match result {
        Ok(order) => {
            tracing::info!(request = %id, redemption = %order["redemption_id"], "redemption payment request paid");
            s.redeem_requests.finish(&id, Some(order.clone()));
            Json(order).into_response()
        }
        Err(r) => {
            s.redeem_requests.finish(&id, None);
            r
        }
    }
}

async fn settle(s: &CheckoutState, pending: &Pending, p: Payload) -> Result<Value, Response> {
    // The token the payload amounts to, named by our public URL whatever
    // URL the wallet knows us by: the keysets decide whether the proofs
    // are ours.
    let mint = MintUrl::from_str(&s.public_url)
        .or_else(|_| MintUrl::from_str(p.mint.as_deref().unwrap_or_default()))
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let token = Token::new(mint, p.proofs, p.memo, CurrencyUnit::Custom("tih".into()));
    let raw = token.to_string();
    let wallet = fresh_wallet(&s.internal_url)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let keysets = all_keysets(&wallet)
        .await
        .map_err(|e| err(StatusCode::BAD_GATEWAY, e))?;
    if token.proofs(&keysets).is_err() {
        return Err(other_mint_refusal(p.mint.as_deref()));
    }
    let checked = inspect_token(&wallet, &raw).await?;
    if checked.unspent_tih < pending.amount_tih {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!(
                "this request is for {} TiH; the payment holds {} unspent TiH. Nothing was spent",
                pending.amount_tih, checked.unspent_tih
            ),
        ));
    }
    open_redemption(
        s,
        &wallet,
        checked,
        &pending.target(),
        pending.blanks.clone(),
        pending.stop_hash.clone(),
    )
    .await
}

/// Why TiH from another mint can't pay a request here.
fn other_mint_refusal(named: Option<&str>) -> Response {
    let from = named.map(str::trim).filter(|m| !m.is_empty()).map_or_else(
        || "another mine".to_string(),
        |m| format!("another mine ({m})"),
    );
    let msg = format!(
        "These TiH are from {from}, not this one. Each mine's TiH are its own rigs' hashes, so only the mine that issued them can redeem them: redeem them there. Nothing was spent."
    );
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": msg, "code": "wrong_mint" })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdk::nuts::nut18::{PaymentRequest, TransportType};

    #[test]
    fn request_decodes_as_nut18() {
        let mint = MintUrl::from_str("https://mint.example").unwrap();
        let id = new_request_id();
        assert!(is_request_id(&id));
        let pay = format!("https://mint.example/checkout/api/redeem-request/{id}/pay");
        let creq = encode_request(&id, 2048, &mint, "Redeem 2048 TiH", &pay).unwrap();
        assert!(creq.starts_with("creqA"));
        let r = PaymentRequest::from_str(&creq).unwrap();
        assert_eq!(r.payment_id.as_deref(), Some(id.as_str()));
        assert_eq!(r.amount.map(u64::from), Some(2048));
        assert_eq!(r.unit, Some(CurrencyUnit::Custom("tih".into())));
        assert_eq!(r.single_use, Some(true));
        assert_eq!(r.mints, vec![mint]);
        // A preference, so wallets that know the mine by another URL pay.
        assert_eq!(r.mint_preferred, Some(true));
        assert_eq!(r.description.as_deref(), Some("Redeem 2048 TiH"));
        assert_eq!(r.transports.len(), 1);
        assert_eq!(r.transports[0]._type, TransportType::HttpPost);
        assert_eq!(r.transports[0].target, pay);
    }

    #[tokio::test]
    async fn other_mint_refusal_names_the_mint() {
        async fn body(r: Response) -> Value {
            let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
            serde_json::from_slice(&b).unwrap()
        }
        let r = other_mint_refusal(Some("https://other.example"));
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let v = body(r).await;
        assert_eq!(v["code"], "wrong_mint");
        let e = v["error"].as_str().unwrap();
        assert!(
            e.contains("(https://other.example)") && e.contains("Nothing was spent"),
            "{e}"
        );
        for named in [None, Some(" ")] {
            let v = body(other_mint_refusal(named)).await;
            assert!(v["error"]
                .as_str()
                .unwrap()
                .starts_with("These TiH are from another mine, not"));
        }
    }

    #[test]
    fn request_ids_are_checked_before_lookup() {
        assert!(!is_request_id("abc"));
        assert!(!is_request_id(&"G".repeat(32)));
        assert!(!is_request_id(&"A".repeat(32)));
    }

    fn pending(created_ms: u64) -> Pending {
        Pending {
            created_ms,
            amount_tih: 1024,
            pool_url: "stratum+tcp://pool.example:3333".into(),
            worker: "w".into(),
            password: None,
            fallbacks: vec![],
            blanks: None,
            stop_hash: None,
            stage: Stage::Unpaid,
        }
    }

    #[test]
    fn a_request_is_paid_once() {
        let book = RequestBook::default();
        book.insert("a".into(), pending(now_ms()));
        assert!(book.begin_paying("a").is_ok());
        assert_eq!(
            book.begin_paying("a").unwrap_err().status(),
            StatusCode::CONFLICT
        );
        // A refused payment frees the request again.
        book.finish("a", None);
        assert!(book.begin_paying("a").is_ok());
        book.finish("a", Some(json!({ "order_id": "o" })));
        assert_eq!(
            book.begin_paying("a").unwrap_err().status(),
            StatusCode::CONFLICT
        );
        assert!(matches!(book.get("a").unwrap().stage, Stage::Paid(_)));
        assert_eq!(
            book.begin_paying("b").unwrap_err().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn unpaid_requests_expire() {
        let book = RequestBook::default();
        book.insert("old".into(), pending(0));
        assert!(book.get("old").is_none());
        assert_eq!(
            book.begin_paying("old").unwrap_err().status(),
            StatusCode::NOT_FOUND
        );
        // The next insert drops it.
        book.insert("new".into(), pending(now_ms()));
        assert_eq!(book.0.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_full_book_drops_its_oldest_unpaid_request() {
        let book = RequestBook::default();
        let now = now_ms();
        {
            let mut m = book.0.lock().unwrap();
            for i in 0..MAX_REQUESTS {
                m.insert(format!("r{i}"), pending(now + i as u64));
            }
            // A payment in flight is never dropped, however old.
            let mut paying = pending(1);
            paying.stage = Stage::Paying;
            m.insert("r0".into(), paying);
        }
        book.insert("new".into(), pending(now + MAX_REQUESTS as u64));
        let m = book.0.lock().unwrap();
        assert_eq!(m.len(), MAX_REQUESTS);
        assert!(m.contains_key("r0") && m.contains_key("new"));
        assert!(!m.contains_key("r1"));
    }

    #[test]
    fn a_book_of_payments_in_flight_still_takes_a_new_request() {
        let book = RequestBook::default();
        {
            let mut m = book.0.lock().unwrap();
            for i in 0..MAX_REQUESTS {
                let mut p = pending(now_ms());
                p.stage = Stage::Paying;
                m.insert(format!("r{i}"), p);
            }
        }
        book.insert("new".into(), pending(now_ms()));
        assert_eq!(book.0.lock().unwrap().len(), MAX_REQUESTS + 1);
    }
}
