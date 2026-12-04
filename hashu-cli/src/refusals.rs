//! Put a payment backend's own refusal back into the mint's error answer.
//!
//! cdk 0.18 answers every payment-backend error with "Payment backend
//! error". Hashu's backends refuse for reasons a wallet should show (rigs
//! down, unencrypted pool, below the floor), so this layer notes the
//! backend's reason while the request runs ([`hashu_mint::detail`]) and
//! swaps it back in.

use axum::body::{to_bytes, Body};
use axum::extract::Request;
use axum::http::header::CONTENT_LENGTH;
use axum::middleware::Next;
use axum::response::Response;

/// NUT-00 error bodies are small; anything bigger is passed on untouched.
const MAX_BODY: usize = 64 * 1024;

/// Axum middleware for the cdk mint router.
pub async fn restore(req: Request, next: Next) -> Response {
    let (resp, noted) = hashu_mint::detail::scope(next.run(req)).await;
    let Some(noted) = noted else {
        return resp;
    };
    if !resp.status().is_client_error() && !resp.status().is_server_error() {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_BODY).await else {
        return Response::from_parts(parts, Body::empty());
    };
    match hashu_mint::detail::restore(&bytes, &noted) {
        Some(out) => {
            parts.headers.remove(CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(out))
        }
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::Router;
    use cdk::cdk_payment::Error;

    async fn refused() -> (axum::http::StatusCode, String) {
        // Stands in for cdk: a backend refuses, cdk hides the reason.
        let p =
            hashu_mint::detail::public(hashu_mint::melt::HashrateMelter::new(Default::default()));
        let unit = hashu_mint::payment::tih_unit();
        let opts = cdk::cdk_payment::OutgoingPaymentOptions::Custom(Box::new(
            cdk::cdk_payment::CustomOutgoingPaymentOptions {
                method: "hashrate".into(),
                request: "not json".into(),
                amount: None,
                max_fee_amount: None,
                timeout_secs: None,
                melt_options: None,
                extra_json: None,
                quote_id: cdk::mint::QuoteId::new(),
            },
        ));
        let _: Result<_, Error> = p.get_payment_quote(&unit, opts).await;
        (
            axum::http::StatusCode::BAD_REQUEST,
            r#"{"code":50000,"detail":"Payment backend error"}"#.into(),
        )
    }

    async fn call(app: Router, path: &str) -> (u16, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let r = reqwest::get(format!("http://{addr}{path}")).await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    #[tokio::test]
    async fn swaps_the_hidden_detail_for_the_backends_reason() {
        let app = Router::new()
            .route("/refused", get(refused))
            .route("/ok", get(|| async { "fine" }))
            .route(
                "/other",
                get(|| async {
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        r#"{"code":11001,"detail":"Token already spent"}"#,
                    )
                }),
            )
            .layer(axum::middleware::from_fn(restore));
        let (code, body) = call(app.clone(), "/refused").await;
        assert_eq!(code, 400);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            v["detail"]
                .as_str()
                .unwrap()
                .contains("invalid hashrate request"),
            "{body}"
        );
        assert_eq!(call(app.clone(), "/ok").await, (200, "fine".into()));
        let (code, body) = call(app, "/other").await;
        assert_eq!(code, 400);
        assert!(body.contains("Token already spent"));
    }
}
