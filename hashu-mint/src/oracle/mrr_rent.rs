//! Renting a rig on MRR from the renter's account.
//!
//! MRR rents a rig onto a saved pool profile, so each rental gets its own
//! saved pool (with its own worker name) and profile first:
//! `PUT /account/pool`, `PUT /account/profile`, `PUT /account/profile/<id>/0`,
//! then `PUT /rental`. The price sent is a cap: MRR rents at the rig's
//! current price only if it is at most that.

use serde_json::{json, Value};

use super::{MrrAccount, MrrError};

/// What to rent and where its hashrate goes.
#[derive(Clone, PartialEq)]
pub struct NewRental {
    pub rig_id: u64,
    pub hours: f64,
    /// Highest price taken, BTC per TH/s per day.
    pub max_btc_per_th_day: f64,
    /// Names the saved pool and profile.
    pub name: String,
    /// Pool host, without `stratum+tcp://`.
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
}

impl std::fmt::Debug for NewRental {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewRental")
            .field("rig_id", &self.rig_id)
            .field("hours", &self.hours)
            .field("name", &self.name)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

/// A rental MRR made.
#[derive(Clone, Debug, PartialEq)]
pub struct Rented {
    pub id: String,
    /// What MRR charged, BTC, without its renter fee.
    pub paid_btc: Option<f64>,
    pub pool_id: String,
    pub profile_id: String,
}

fn text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

impl MrrAccount {
    /// A signed call to `endpoint`; the answer's `data`.
    async fn signed(
        &self,
        method: reqwest::Method,
        endpoint: &str,
        body: Option<Value>,
    ) -> Result<Value, MrrError> {
        let nonce = self.nonce();
        let mut req = self
            .http
            .request(method, format!("{}{endpoint}", self.base))
            .header("Accept", "application/json")
            .header("x-api-key", &self.key)
            .header("x-api-nonce", nonce.to_string())
            .header("x-api-sign", self.sign(nonce, endpoint));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let b: Value = match resp.json().await {
            Ok(b) => b,
            Err(_) if !status.is_success() => {
                return Err(MrrError::Status {
                    status,
                    body: String::new(),
                })
            }
            Err(e) => return Err(e.into()),
        };
        if b.get("success").and_then(Value::as_bool) != Some(true) {
            let msg = b
                .pointer("/data/message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| b.to_string());
            return Err(MrrError::Api(msg));
        }
        Ok(b.get("data").cloned().unwrap_or(Value::Null))
    }

    /// Make the pool and profile, then rent. If a step fails, what it made
    /// is deleted again (best effort) and the error returned.
    pub async fn rent(&self, r: &NewRental) -> Result<Rented, MrrError> {
        use reqwest::Method;
        let pool = self
            .signed(
                Method::PUT,
                "/account/pool",
                Some(json!({
                    "type": self.algo,
                    "name": r.name,
                    "host": r.host,
                    "port": r.port,
                    "user": r.user,
                    "pass": r.pass,
                    "notes": "hashu",
                })),
            )
            .await?;
        let pool_id =
            text(pool.get("id")).ok_or_else(|| MrrError::Api(format!("no pool id in {pool}")))?;
        let made = async {
            let prof = self
                .signed(
                    Method::PUT,
                    "/account/profile",
                    Some(json!({ "name": r.name, "algo": self.algo })),
                )
                .await?;
            let profile_id = text(prof.get("pid").or_else(|| prof.get("id")))
                .ok_or_else(|| MrrError::Api(format!("no profile id in {prof}")))?;
            Ok::<_, MrrError>(profile_id)
        };
        let profile_id = match made.await {
            Ok(p) => p,
            Err(e) => {
                self.forget(Some(&pool_id), None).await;
                return Err(e);
            }
        };
        let rented = async {
            self.signed(
                Method::PUT,
                &format!("/account/profile/{profile_id}/0"),
                Some(json!({ "poolid": pool_id })),
            )
            .await?;
            let d = self
                .signed(
                    Method::PUT,
                    "/rental",
                    Some(json!({
                        "rig": r.rig_id,
                        "length": r.hours,
                        "profile": profile_id,
                        "currency": "BTC",
                        "rate": { "type": "th", "price": r.max_btc_per_th_day },
                    })),
                )
                .await?;
            let id =
                text(d.get("id")).ok_or_else(|| MrrError::Api(format!("no rental id in {d}")))?;
            let paid = d
                .pointer("/price/paid")
                .and_then(|v| match v {
                    Value::String(s) => s.parse().ok(),
                    v => v.as_f64(),
                })
                .filter(|p: &f64| p.is_finite() && *p >= 0.0);
            Ok::<_, MrrError>((id, paid))
        };
        match rented.await {
            Ok((id, paid_btc)) => Ok(Rented {
                id,
                paid_btc,
                pool_id,
                profile_id,
            }),
            Err(e) => {
                self.forget(Some(&pool_id), Some(&profile_id)).await;
                Err(e)
            }
        }
    }

    /// Delete a saved pool and profile; failures are only logged.
    pub async fn forget(&self, pool_id: Option<&str>, profile_id: Option<&str>) {
        use reqwest::Method;
        if let Some(p) = profile_id {
            if let Err(e) = self
                .signed(Method::DELETE, &format!("/account/profile/{p}"), None)
                .await
            {
                tracing::warn!(error = %e, profile = p, "could not delete an MRR pool profile");
            }
        }
        if let Some(p) = pool_id {
            if let Err(e) = self
                .signed(Method::DELETE, &format!("/account/pool/{p}"), None)
                .await
            {
                tracing::warn!(error = %e, pool = p, "could not delete an MRR saved pool");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oracle::fake_http::{json, serve};
    use serde_json::json as j;

    fn order() -> NewRental {
        NewRental {
            rig_id: 41784,
            hours: 6.0,
            max_btc_per_th_day: 0.0000006,
            name: "mrr-accio-lumos".into(),
            host: "mine.example".into(),
            port: 3335,
            user: "op.mrr-accio-lumos".into(),
            pass: "secret".into(),
        }
    }

    #[tokio::test]
    async fn rents_onto_its_own_pool_and_profile() {
        let srv = serve(|r| match (r.method.as_str(), r.path.as_str()) {
            ("PUT", "/account/pool") => json(j!({ "success": true, "data": { "id": "103487" } })),
            ("PUT", "/account/profile") => json(j!({ "success": true, "data": { "pid": "41818" } })),
            ("PUT", "/account/profile/41818/0") => {
                json(j!({ "success": true, "data": { "id": "41818", "success": true } }))
            }
            ("PUT", "/rental") => json(j!({ "success": true, "data": {
                "id": "1170089", "price": { "advertised": "0.00000279", "paid": "0.00020927", "currency": "BTC" } } })),
            _ => json(j!({ "success": false, "data": { "message": "nope" } })),
        })
        .await;
        let a = MrrAccount::with_base(srv.base.clone(), "sha256ab".into(), "K".into(), "S".into());
        let got = a.rent(&order()).await.unwrap();
        assert_eq!(
            got,
            Rented {
                id: "1170089".into(),
                paid_btc: Some(0.00020927),
                pool_id: "103487".into(),
                profile_id: "41818".into(),
            }
        );
        let seen = srv.requests();
        let paths: Vec<_> = seen.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/account/pool",
                "/account/profile",
                "/account/profile/41818/0",
                "/rental"
            ]
        );
        let pool: Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(pool["user"], "op.mrr-accio-lumos");
        assert_eq!(pool["type"], "sha256ab");
        assert_eq!(pool["port"], 3335);
        let rent: Value = serde_json::from_str(&seen[3].body).unwrap();
        assert_eq!(rent["rig"], 41784);
        assert_eq!(rent["profile"], "41818");
        assert_eq!(rent["rate"]["type"], "th");
        assert_eq!(rent["rate"]["price"], 0.0000006);
        assert!(seen.iter().all(|r| r.headers.contains_key("x-api-sign")));
        // The password never shows in logs.
        assert!(!format!("{:?}", order()).contains("secret"));
    }

    #[tokio::test]
    async fn a_refused_rental_deletes_its_pool_and_profile() {
        let srv = serve(|r| match (r.method.as_str(), r.path.as_str()) {
            ("PUT", "/account/pool") => json(j!({ "success": true, "data": { "id": 7 } })),
            ("PUT", "/account/profile") => json(j!({ "success": true, "data": { "pid": 8 } })),
            ("PUT", "/account/profile/8/0") => json(j!({ "success": true, "data": {} })),
            ("DELETE", _) => json(j!({ "success": true, "data": {} })),
            _ => json(j!({ "success": false, "data": { "message": "Rig is not available" } })),
        })
        .await;
        let a = MrrAccount::with_base(srv.base.clone(), "sha256ab".into(), "K".into(), "S".into());
        let e = a.rent(&order()).await.unwrap_err();
        assert!(e.to_string().contains("Rig is not available"), "{e}");
        let del: Vec<_> = srv
            .requests()
            .into_iter()
            .filter(|r| r.method == "DELETE")
            .map(|r| r.path)
            .collect();
        assert_eq!(del, ["/account/profile/8", "/account/pool/7"]);
    }

    #[tokio::test]
    async fn a_refused_pool_stops_before_anything_else() {
        let srv =
            serve(|_| json(j!({ "success": false, "data": { "message": "no permission" } }))).await;
        let a = MrrAccount::with_base(srv.base.clone(), "sha256ab".into(), "K".into(), "S".into());
        assert!(a.rent(&order()).await.is_err());
        assert_eq!(srv.requests().len(), 1);
        // A profile refusal deletes the pool.
        let srv = serve(|r| match r.path.as_str() {
            "/account/pool" if r.method == "PUT" => {
                json(j!({ "success": true, "data": { "id": "5" } }))
            }
            "/account/pool/5" => json(j!({ "success": false, "data": { "message": "x" } })),
            _ => (500, "text/plain", String::new()),
        })
        .await;
        let a = MrrAccount::with_base(srv.base.clone(), "sha256ab".into(), "K".into(), "S".into());
        assert!(a.rent(&order()).await.is_err());
        let last = srv.requests().pop().unwrap();
        assert_eq!(
            (last.method.as_str(), last.path.as_str()),
            ("DELETE", "/account/pool/5")
        );
    }
}
