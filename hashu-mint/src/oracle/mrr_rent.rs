//! Renting a rig on MRR from the renter's account.
//!
//! MRR rents a rig onto a saved pool profile, so each rental gets its own
//! saved pool (with its own worker name) and profile first:
//! `PUT /account/pool`, `PUT /account/profile`, `PUT /account/profile/<id>/0`,
//! then `PUT /rental`. The price sent is a cap: MRR rents at the rig's
//! current price only if it is at most that.

use serde_json::{json, Value};

use super::{num, truthy, unit_to_ph, MrrAccount, MrrError};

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

/// One of the account's rentals, running or finished, as `GET /rental`
/// lists it.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct RentalRecord {
    pub id: String,
    pub rig_id: Option<String>,
    pub rig_name: String,
    /// Advertised (paid-for) hashrate, TH/s.
    pub ths: f64,
    /// MRR's average over the rental, TH/s; often pruned to 0 later.
    pub avg_ths: Option<f64>,
    /// What was paid, BTC, without the renter fee.
    pub paid_btc: Option<f64>,
    /// Hours bought, extensions included.
    pub hours: f64,
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
    pub ended: bool,
}

/// `2017-12-13 02:46:05 UTC` (or unix seconds) to unix ms.
fn when(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    if let Some(s) = num(v).filter(|s| *s > 1e9) {
        return Some((s * 1000.0) as u64);
    }
    let s = v.as_str()?.trim().trim_end_matches("UTC").trim();
    let f = time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
    let t = time::PrimitiveDateTime::parse(s, &f).ok()?.assume_utc();
    u64::try_from(t.unix_timestamp()).ok().map(|s| s * 1000)
}

fn record(r: &Value, now_ms: u64) -> Option<RentalRecord> {
    let id = text(r.get("id"))?;
    let rate = |p: &str| {
        let h = r.pointer(p)?;
        let unit = h.get("type").and_then(Value::as_str).unwrap_or("th");
        Some(num(h.get("hash")?)? * unit_to_ph(unit)? * 1e3)
    };
    let ths = rate("/hashrate/advertised").filter(|t| t.is_finite() && *t > 0.0)?;
    let btc = r
        .pointer("/price/currency")
        .and_then(Value::as_str)
        .is_none_or(|c| c.eq_ignore_ascii_case("BTC"));
    let hours = r.get("length").and_then(num).unwrap_or(0.0)
        + r.get("extended").and_then(num).unwrap_or(0.0);
    let start_ms = when(r.get("start_unix")).or_else(|| when(r.get("start")));
    let end_ms = when(r.get("end_unix")).or_else(|| when(r.get("end")));
    Some(RentalRecord {
        id,
        rig_id: text(r.pointer("/rig/id")),
        rig_name: r
            .pointer("/rig/name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        ths,
        avg_ths: rate("/hashrate/average"),
        paid_btc: btc
            .then(|| r.pointer("/price/paid").and_then(num))
            .flatten(),
        hours,
        start_ms,
        end_ms,
        ended: truthy(r.get("ended")) || end_ms.is_some_and(|e| e <= now_ms),
    })
}

impl MrrAccount {
    /// The account's rentals as renter: running ones, or with `history`
    /// finished ones, newest first, at most `limit`.
    pub async fn rentals(&self, history: bool, limit: u32) -> Result<Vec<RentalRecord>, MrrError> {
        let endpoint = "/rental";
        let nonce = self.nonce();
        let resp = self
            .http
            .get(format!("{}{endpoint}", self.base))
            .header("Accept", "application/json")
            .header("x-api-key", &self.key)
            .header("x-api-nonce", nonce.to_string())
            .header("x-api-sign", self.sign(nonce, endpoint))
            .query(&[
                ("type", "renter"),
                ("algo", self.algo.as_str()),
                ("history", if history { "true" } else { "false" }),
                ("limit", &limit.to_string()),
            ])
            .send()
            .await?;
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
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or_default();
        let list = b
            .pointer("/data/rentals")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(list.iter().filter_map(|r| record(r, now)).collect())
    }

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
    async fn lists_running_and_finished_rentals() {
        let srv = serve(|r| match r.query.get("history").map(String::as_str) {
            Some("true") => json(j!({ "success": true, "data": { "rentals": [
                { "id": "1124219", "hashrate": { "advertised": { "hash": 32, "type": "th" },
                    "average": { "hash": "30.5", "type": "th" } },
                  "price": { "paid": "0.00000518", "currency": "BTC" }, "length": "6", "extended": "1",
                  "start": "2026-12-30 02:46:05 UTC", "end": "2026-12-30 09:46:05 UTC",
                  "rig": { "id": "51283", "name": "S19 32T" } },
                { "id": "9", "hashrate": { "advertised": { "hash": 1, "type": "ph" } },
                  "price": { "paid": "0.1", "currency": "LTC" }, "length": 3, "start_unix": 1798000000, "end_unix": 1798010800 },
                { "id": "bad", "hashrate": {} },
            ] } })),
            _ => json(j!({ "success": false, "data": { "message": "no" } })),
        })
        .await;
        let a = MrrAccount::with_base(srv.base.clone(), "sha256ab".into(), "K".into(), "S".into());
        let got = a.rentals(true, 25).await.unwrap();
        assert_eq!(got.len(), 2, "a record with no hashrate is skipped");
        let r = &got[0];
        assert_eq!(
            (r.id.as_str(), r.rig_id.as_deref(), r.rig_name.as_str()),
            ("1124219", Some("51283"), "S19 32T")
        );
        assert_eq!(
            (r.ths, r.avg_ths, r.paid_btc, r.hours),
            (32.0, Some(30.5), Some(0.00000518), 7.0)
        );
        assert_eq!(r.start_ms, Some(1_798_598_765_000));
        assert_eq!(r.end_ms, Some(1_798_598_765_000 + 7 * 3_600_000));
        assert!(r.ended);
        assert_eq!(
            (got[1].ths, got[1].paid_btc, got[1].start_ms),
            (1000.0, None, Some(1_798_000_000_000))
        );
        let q = &srv.requests()[0];
        assert_eq!(
            (q.query["type"].as_str(), q.query["limit"].as_str()),
            ("renter", "25")
        );
        assert!(a
            .rentals(false, 5)
            .await
            .unwrap_err()
            .to_string()
            .contains("no"));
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
