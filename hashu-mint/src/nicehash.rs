//! NiceHash API client: enough to check an operator's API key and read
//! the balance the mine could buy hashrate with.
//!
//! Every private call is signed the way NiceHash's REST docs and their
//! reference clients (`nicehash/rest-clients-demo`) describe:
//!
//! ```text
//! X-Auth = <key>:hex(HMAC-SHA256(secret,
//!     key \0 time \0 nonce \0 \0 org \0 \0 METHOD \0 path \0 query))
//! ```
//!
//! with `X-Time` (ms, taken from NiceHash's own `GET /api/v2/time` so a
//! skewed clock can't break it), `X-Nonce`, `X-Organization-Id` and
//! `X-Request-Id` headers.

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

pub const DEFAULT_BASE_URL: &str = "https://api2.nicehash.com";

#[derive(Debug, thiserror::Error)]
pub enum NiceHashError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("NiceHash answered {status}: {message}")]
    Status {
        status: reqwest::StatusCode,
        message: String,
    },
    #[error("unexpected NiceHash answer: {0}")]
    Shape(String),
}

/// A NiceHash wallet balance in one currency.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Balance {
    /// `BTC` or `USDT`.
    pub currency: String,
    /// Spendable now, e.g. on a new hashpower order.
    pub available: f64,
    /// Available plus what open orders and withdrawals hold.
    pub total: f64,
}

/// An API key of one NiceHash organization.
pub struct NiceHashAccount {
    http: reqwest::Client,
    base: String,
    key: String,
    secret: String,
    org_id: String,
}

impl std::fmt::Debug for NiceHashAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NiceHashAccount")
            .field("base", &self.base)
            .field("org_id", &self.org_id)
            .finish_non_exhaustive()
    }
}

impl NiceHashAccount {
    pub fn with_base(base: String, key: String, secret: String, org_id: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("reqwest client build");
        Self {
            http,
            base: base.trim_end_matches('/').to_string(),
            key,
            secret,
            org_id,
        }
    }

    /// The `X-Auth` value for one request.
    pub fn sign(&self, time_ms: u64, nonce: &str, method: &str, path: &str, query: &str) -> String {
        use hmac::{Hmac, Mac};
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(self.secret.as_bytes())
            .expect("hmac takes any key length");
        let time = time_ms.to_string();
        let parts = [
            self.key.as_str(),
            &time,
            nonce,
            "",
            &self.org_id,
            "",
            method,
            path,
            query,
        ];
        mac.update(parts.join("\0").as_bytes());
        format!("{}:{}", self.key, hex::encode(mac.finalize().into_bytes()))
    }

    /// NiceHash's clock, in ms (`GET /api/v2/time`, no key needed).
    pub async fn server_time(&self) -> Result<u64, NiceHashError> {
        let v = self
            .get_json(self.http.get(format!("{}/api/v2/time", self.base)))
            .await?;
        v.get("serverTime")
            .and_then(Value::as_u64)
            .ok_or_else(|| NiceHashError::Shape(format!("no serverTime in {v}")))
    }

    /// `GET /main/api/v2/accounting/account2/{currency}`: this key's
    /// balance. Fails if NiceHash refuses the key, secret or organization.
    pub async fn balance(&self, currency: &str) -> Result<Balance, NiceHashError> {
        let path = format!("/main/api/v2/accounting/account2/{currency}");
        let time = self.server_time().await?;
        let nonce = format!("{:032x}", rand::random::<u128>());
        let auth = self.sign(time, &nonce, "GET", &path, "");
        let req = self
            .http
            .get(format!("{}{path}", self.base))
            .header("X-Time", time.to_string())
            .header("X-Nonce", &nonce)
            .header("X-Organization-Id", &self.org_id)
            .header("X-Request-Id", format!("{:032x}", rand::random::<u128>()))
            .header("X-Auth", auth);
        let v = self.get_json(req).await?;
        let num = |k: &str| -> Option<f64> {
            match v.get(k)? {
                Value::String(s) => s.parse().ok(),
                Value::Number(n) => n.as_f64(),
                _ => None,
            }
        };
        Ok(Balance {
            currency: v
                .get("currency")
                .and_then(Value::as_str)
                .unwrap_or(currency)
                .to_string(),
            available: num("available")
                .ok_or_else(|| NiceHashError::Shape(format!("no available in {v}")))?,
            total: num("totalBalance").unwrap_or_default(),
        })
    }

    async fn get_json(&self, req: reqwest::RequestBuilder) -> Result<Value, NiceHashError> {
        let resp = req.header("Accept", "application/json").send().await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            // NiceHash errors: {"error_id": …, "errors": [{"code", "message"}]}.
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v.pointer("/errors/0/message")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| text.chars().take(200).collect());
            return Err(NiceHashError::Status { status, message });
        }
        serde_json::from_str(&text).map_err(|e| NiceHashError::Shape(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, header_exists, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn account(base: String) -> NiceHashAccount {
        NiceHashAccount::with_base(base, "key-1".into(), "secret-1".into(), "org-1".into())
    }

    #[test]
    fn signs_like_the_reference_client() {
        // python3 -c "import hmac,hashlib;print(hmac.new(b'secret-1',
        //   b'key-1\x001700000000000\x00n1\x00\x00org-1\x00\x00GET\x00/p\x00a=1',
        //   hashlib.sha256).hexdigest())"
        let a = account("http://x/".into());
        assert_eq!(
            a.sign(1_700_000_000_000, "n1", "GET", "/p", "a=1"),
            "key-1:8f92e9f2332c16dd1a476ffcc99f0f8c39d48fa786c6a1f011f6aa08243808f0"
        );
        assert!(!format!("{a:?}").contains("secret-1"));
        assert!(format!("{a:?}").contains("org-1"));
    }

    #[tokio::test]
    async fn reads_the_balance_with_a_signed_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v2/time"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "serverTime": 1_700_000_000_000u64 })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/main/api/v2/accounting/account2/BTC"))
            .and(header("X-Organization-Id", "org-1"))
            .and(header("X-Time", "1700000000000"))
            .and(header_exists("X-Nonce"))
            .and(header_exists("X-Request-Id"))
            .and(header_exists("X-Auth"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "currency": "BTC", "available": "0.00120000", "totalBalance": "0.00150000"
            })))
            .mount(&server)
            .await;
        let b = account(server.uri()).balance("BTC").await.unwrap();
        assert_eq!(
            b,
            Balance {
                currency: "BTC".into(),
                available: 0.0012,
                total: 0.0015
            }
        );
    }

    #[tokio::test]
    async fn refusals_and_odd_answers_are_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v2/time"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "serverTime": 5 })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/main/api/v2/accounting/account2/BTC"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "error_id": "x", "errors": [{ "code": 2000, "message": "Invalid session" }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/main/api/v2/accounting/account2/USDT"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "available": 7 })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/main/api/v2/accounting/account2/LTC"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/main/api/v2/accounting/account2/ETH"))
            .respond_with(ResponseTemplate::new(502).set_body_string("bad gateway"))
            .mount(&server)
            .await;
        let a = account(server.uri());
        let e = a.balance("BTC").await.unwrap_err().to_string();
        assert!(e.contains("401") && e.contains("Invalid session"), "{e}");
        // A number balance, no currency or total in the answer.
        let b = a.balance("USDT").await.unwrap();
        assert_eq!(
            (b.currency.as_str(), b.available, b.total),
            ("USDT", 7.0, 0.0)
        );
        assert!(a
            .balance("LTC")
            .await
            .unwrap_err()
            .to_string()
            .contains("no available"));
        assert!(a
            .balance("ETH")
            .await
            .unwrap_err()
            .to_string()
            .contains("bad gateway"));

        // No serverTime, and a body that is not JSON.
        let bad = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v2/time"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&bad)
            .await;
        assert!(account(bad.uri())
            .balance("BTC")
            .await
            .unwrap_err()
            .to_string()
            .contains("serverTime"));
        bad.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("nope"))
            .mount(&bad)
            .await;
        assert!(matches!(
            account(bad.uri()).server_time().await,
            Err(NiceHashError::Shape(_))
        ));
    }
}
