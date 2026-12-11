//! The hosted-mine waitlist over HTTP: the public sign-up form's routes on
//! the mint port, and the operator's page, list, CSV export and removal on
//! the control port (a listener each, as the daemon serves them).

use std::sync::Arc;

use hashu_cli::waitlist::{operator_router, router, Waitlist};
use reqwest::StatusCode;
use serde_json::{json, Value};

struct Site {
    url: String,
    /// The operator's side.
    op: String,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

impl Site {
    async fn sign_up(&self, from: &str, body: Value) -> (StatusCode, Value) {
        let r = self
            .http
            .post(format!("{}/waitlist/api", self.url))
            .header("x-forwarded-for", format!("{from}, 10.0.0.1"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let code = r.status();
        (code, r.json().await.unwrap_or(Value::Null))
    }

    async fn op(&self, path: &str) -> reqwest::Response {
        self.http
            .get(format!("{}{path}", self.op))
            .send()
            .await
            .unwrap()
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.http
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .unwrap()
    }
}

async fn start() -> Site {
    let dir = tempfile::tempdir().unwrap();
    let w = Arc::new(Waitlist::open(dir.path().join("waitlist.jsonl")).unwrap());
    let serve = |app: axum::Router| async move {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });
        url
    };
    let url = serve(router(w.clone(), Some("hashu.example"))).await;
    let op = serve(operator_router(w)).await;
    Site {
        url,
        op,
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        _dir: dir,
    }
}

#[tokio::test]
async fn public_form_routes() {
    let site = start().await;
    let r = site.get("/waitlist").await;
    assert_eq!(r.status(), StatusCode::PERMANENT_REDIRECT);
    let page = site.get("/waitlist/").await.text().await.unwrap();
    assert!(page.contains("hashu.example"));
    assert!(!page.contains("{{SUPPLIER_DOMAIN}}"));
    // The supplier terms questionnaire is filled in, with the domain.
    assert!(!page.contains("{{TERMS}}"));
    assert!(page.contains("name=\"terms.fee\""));
    assert!(page.contains("&lt;name&gt;.hashu.example"));
    let open: Value = site.get("/waitlist/api").await.json().await.unwrap();
    assert_eq!(open["open"], true);

    // JSON only.
    let r = site
        .http
        .post(format!("{}/waitlist/api", site.url))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("email=a%40b.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let r = site
        .http
        .post(format!("{}/waitlist/api", site.url))
        .header("content-type", "application/json")
        .body("[1,")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    // Too big a body.
    let (code, _) = site
        .sign_up("1.1.1.1", json!({ "note": "x".repeat(8 * 1024) }))
        .await;
    assert_eq!(code, StatusCode::PAYLOAD_TOO_LARGE);

    let (code, v) = site.sign_up("1.1.1.1", json!({ "email": "nope" })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().contains("email"), "{v}");

    // The honeypot: "ok", but nothing kept.
    let (code, v) = site
        .sign_up(
            "1.1.1.1",
            json!({ "email": "bot@spam.example", "website": "http://spam.example" }),
        )
        .await;
    assert_eq!((code, v["ok"].clone()), (StatusCode::OK, json!(true)));
    let list: Value = site.op("/api/waitlist").await.json().await.unwrap();
    assert_eq!(list["count"], 0);
}

#[tokio::test]
async fn sign_ups_are_listed_exported_and_removed() {
    let site = start().await;
    let miner = json!({
        "email": "miner@example.com",
        "mint_name": "bigrig",
        "hashrate_ths": "1.5",
        "hashrate_unit": "PH/s",
        "payout": ["lightning", "other"],
        "payout_other": "=HYPERLINK(\"x\")",
        "note": "say \"hi\"",
        "terms": { "fee": { "choice": "le1" }, "exit": { "choice": "other", "other": "90 days" } },
    });
    let (code, v) = site.sign_up("2.2.2.2", miner.clone()).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert!(v.get("already").is_none());
    let (code, v) = site.sign_up("2.2.2.2", miner).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["already"], true);

    let list: Value = site.op("/api/waitlist").await.json().await.unwrap();
    assert_eq!(list["count"], 1);
    let id = list["entries"][0]["id"].as_str().unwrap().to_string();
    // Answers come back with the questions the operator page labels them by.
    assert_eq!(list["entries"][0]["terms"]["fee"]["choice"], "le1");
    assert_eq!(list["terms"][0]["key"], "fee");

    let r = site.op("/api/waitlist.csv").await;
    assert!(r.headers()["content-type"]
        .to_str()
        .unwrap()
        .starts_with("text/csv"));
    let csv = r.text().await.unwrap();
    let mut lines = csv.lines();
    let head = lines.next().unwrap();
    assert!(head.starts_with("id,at,email"));
    assert!(
        head.contains(",terms_fee,") && head.ends_with(",terms_compliance"),
        "{head}"
    );
    let row = lines.next().unwrap();
    assert!(row.contains("\"miner@example.com\""), "{row}");
    assert!(row.contains("\"bigrig\""), "{row}");
    // Spreadsheet formulas are neutralised and quotes doubled.
    assert!(row.contains("\"'=HYPERLINK(\"\"x\"\")\""), "{row}");
    assert!(row.contains("\"say \"\"hi\"\"\""), "{row}");
    assert!(
        row.contains("\"1% or less\"") && row.contains("\"90 days\""),
        "{row}"
    );

    let page = site.op("/waitlist").await;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(page.text().await.unwrap().contains("<html"));

    let del = |id: String| {
        let http = site.http.clone();
        let url = format!("{}/api/waitlist/{id}", site.op);
        async move { http.delete(url).send().await.unwrap().status() }
    };
    assert_eq!(del("no-such-id".into()).await, StatusCode::NOT_FOUND);
    assert_eq!(del(id).await, StatusCode::OK);
    let list: Value = site.op("/api/waitlist").await.json().await.unwrap();
    assert_eq!(list["count"], 0);
}

#[tokio::test]
async fn one_sender_is_rate_limited() {
    let site = start().await;
    let mut last = StatusCode::OK;
    for i in 0..6 {
        let (code, _) = site
            .sign_up("3.3.3.3", json!({ "email": format!("m{i}@example.com") }))
            .await;
        last = code;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    // Someone else still gets in.
    let (code, _) = site
        .sign_up("4.4.4.4", json!({ "email": "other@example.com" }))
        .await;
    assert_eq!(code, StatusCode::OK);
}
