//! The buyer's checkout over HTTP: buy TiH over Lightning, pay, get the
//! token. A real in-process cdk mint (TiH unit, `hashrate` melt) sells over
//! cdk's fake Lightning node, which marks each invoice paid on its own.
//!
//! Covers `POST /checkout/api/buy`'s refusals (amount, rail, pause,
//! capacity), the whole buy → poll → token flow, that polling again does
//! not mint twice, that the token checks out, and the small routes.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cdk::mint::{MintBuilder, MintMeltLimits, UnitConfig};
use cdk::nuts::{CurrencyUnit, PaymentMethod};
use cdk_fake_wallet::FakeWallet;
use hashu_cli::checkout::CheckoutState;
use hashu_cli::operator::{ControlledPricer, MintControls};
use hashu_cli::orders::OrderBook;
use hashu_core::redemption::RedemptionLedger;
use hashu_mint::capacity::{CapacityBook, MIN_PURCHASE_TIH};
use hashu_mint::lightning::add_lightning_issuance;
use hashu_mint::melt::{HashrateMelter, METHOD as HASHRATE};
use hashu_mint::payment::{tih_unit, TihIssuer};
use hashu_mint::pricing::{PricingError, TihPricer};
use hashu_proxy::meter::HashrateMeter;
use hashu_proxy::ProxyMetrics;
use reqwest::StatusCode;
use serde_json::{json, Value};

const MAX_TIH: u64 = 1 << 20;

#[derive(Debug)]
struct TenSatsPerTih;
impl TihPricer for TenSatsPerTih {
    fn price(&self, amount_tih: u64) -> Result<u64, PricingError> {
        Ok(amount_tih * 10)
    }
}

struct Shop {
    url: String,
    http: reqwest::Client,
    controls: Arc<MintControls>,
    capacity: Arc<CapacityBook>,
}

impl Shop {
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        let r = self
            .http
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .unwrap();
        let code = r.status();
        (code, r.json().await.unwrap_or(Value::Null))
    }
    async fn post(&self, path: &str, body: &str) -> (StatusCode, Value) {
        let r = self
            .http
            .post(format!("{}{path}", self.url))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let code = r.status();
        (code, r.json().await.unwrap_or(Value::Null))
    }
    async fn buy(&self, body: Value) -> (StatusCode, Value) {
        self.post("/checkout/api/buy", &body.to_string()).await
    }
}

async fn start() -> Shop {
    let ledger = Arc::new(RedemptionLedger::new());
    let mut b = MintBuilder::new(Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()));
    b.configure_unit(
        tih_unit(),
        UnitConfig {
            amounts: (0..21).map(|i| 1u64 << i).collect(),
            input_fee_ppk: 0,
        },
    )
    .unwrap();
    b.add_payment_processor(
        tih_unit(),
        PaymentMethod::Custom(HASHRATE.into()),
        MintMeltLimits::new(1, MAX_TIH),
        Arc::new(HashrateMelter::new(ledger.clone()).with_min_tih(1)),
    )
    .await
    .unwrap();
    // Uncapped unless a test turns the limit on.
    let capacity = Arc::new(CapacityBook::new());
    capacity.set_limit(Some(false));
    let controls = Arc::new(MintControls::with_capacity(0, capacity.clone()));
    let sats = Arc::new(ControlledPricer::new(
        Arc::new(TenSatsPerTih),
        controls.clone(),
    ));
    let node = FakeWallet::new(
        cdk::types::FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 0.0,
        },
        HashMap::new(),
        HashSet::new(),
        1,
        CurrencyUnit::Sat,
    );
    let issuer = TihIssuer::new(sats.clone(), Arc::new(node), CurrencyUnit::Sat);
    let b = add_lightning_issuance(b, issuer, MintMeltLimits::new(1, MAX_TIH))
        .await
        .unwrap();
    let seed: [u8; 64] = std::array::from_fn(|_| rand::random());
    let mint = Arc::new(
        b.build_with_seed(
            Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()),
            &seed,
        )
        .await
        .unwrap(),
    );
    mint.start().await.unwrap();
    let mint_app =
        cdk_axum::create_mint_router(mint.clone(), vec![HASHRATE.to_string(), "bolt11".into()])
            .await
            .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mint_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mint_app).await });

    let meter = Arc::new(HashrateMeter::new(
        Arc::new(ProxyMetrics::default()),
        ledger.clone(),
        Duration::from_secs(60),
    ));
    let state = Arc::new(CheckoutState::new(
        mint_url.clone(),
        mint_url,
        controls.clone(),
        Some(sats),
        None,
        vec!["bolt11".into()],
        1,
        MAX_TIH,
        ledger,
        mint,
        meter,
        Arc::new(OrderBook::new()),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = hashu_cli::checkout::router(state);
    tokio::spawn(async move { axum::serve(listener, app).await });
    Shop {
        url,
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        controls,
        capacity,
    }
}

#[tokio::test]
async fn buy_refuses_bad_orders() {
    let shop = start().await;
    let (code, _) = shop.post("/checkout/api/buy", "{oops").await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    for amount in [
        json!(MIN_PURCHASE_TIH - 1),
        json!(MAX_TIH + 1),
        json!("2048"),
        Value::Null,
    ] {
        let (code, v) = shop.buy(json!({ "amount_tih": amount })).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{amount}: {v}");
        assert!(v["error"].as_str().unwrap().contains("amount_tih must be"));
    }
    let (code, v) = shop
        .buy(json!({ "amount_tih": 2048, "method": "usdt" }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(v["error"]
        .as_str()
        .unwrap()
        .contains("does not sell over usdt"));

    shop.controls.set_issuance_paused(true);
    let (code, v) = shop.buy(json!({ "amount_tih": 2048 })).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    shop.controls.set_issuance_paused(false);

    // Capacity on with nothing rented: nothing to sell.
    shop.capacity.set_limit(Some(true));
    let (code, v) = shop.buy(json!({ "amount_tih": 2048 })).await;
    assert_eq!(code, StatusCode::CONFLICT, "{v}");
    shop.capacity.set_limit(Some(false));

    let (code, _) = shop.get("/checkout/api/buy/no-such-quote").await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn buy_pay_and_get_the_token() {
    let shop = start().await;
    let (code, v) = shop.buy(json!({ "amount_tih": 2048 })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["state"], "unpaid");
    assert_eq!(v["method"], "bolt11");
    assert_eq!(v["amount_tih"], 2048);
    assert_eq!(v["price"], 20_480);
    assert!(v["request"].as_str().unwrap().starts_with("lnbc"), "{v}");
    assert!(v["qr_svg"].as_str().unwrap().contains("<svg"));
    assert!(v["token"].is_null());
    let id = v["id"].as_str().unwrap().to_string();

    // The fake node pays the invoice shortly; the page polls until then.
    let deadline = Instant::now() + Duration::from_secs(30);
    let issued = loop {
        let (code, v) = shop.get(&format!("/checkout/api/buy/{id}")).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        if v["state"] == "issued" {
            break v;
        }
        assert_eq!(v["state"], "unpaid");
        assert!(Instant::now() < deadline, "never paid");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let token = issued["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("cashuB"), "{issued}");
    assert!(issued["token_qr"].is_array() || issued["token_qr"].is_string());

    // Polling again shows the same token: nothing is minted twice.
    let (_, again) = shop.get(&format!("/checkout/api/buy/{id}")).await;
    assert_eq!(again["state"], "issued");
    assert_eq!(again["token"], token.as_str());

    // The token is good for 2,048 TiH at this mine.
    let (code, t) = shop
        .post(
            "/checkout/api/token",
            &json!({ "token": token }).to_string(),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{t}");
    assert_eq!(t["amount_tih"], 2048);
    assert_eq!(t["spent_tih"], 0);
    assert_eq!(t["redeemable"], true);
}

#[tokio::test]
async fn small_routes_answer() {
    let shop = start().await;
    let r = shop
        .http
        .get(format!("{}/checkout", shop.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(r.headers()["location"], "/checkout/");

    let r = shop
        .http
        .get(format!("{}/checkout/scan.js", shop.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.headers()["content-type"]
        .to_str()
        .unwrap()
        .contains("javascript"));
    assert!(!r.text().await.unwrap().is_empty());

    // CORS preflight for a wallet on another origin.
    let r = shop
        .http
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/checkout/api/pool-check", shop.url),
        )
        .header("origin", "https://wallet.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(r.headers()["access-control-allow-origin"], "*");

    let (code, info) = shop.get("/checkout/api/info").await;
    assert_eq!(code, StatusCode::OK);
    assert!(info.is_object(), "{info}");

    // A token that isn't one.
    let (code, _) = shop
        .post(
            "/checkout/api/token",
            &json!({ "token": "hello" }).to_string(),
        )
        .await;
    assert!(code.is_client_error(), "{code}");
}
