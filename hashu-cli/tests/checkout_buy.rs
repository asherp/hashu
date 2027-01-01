//! The buyer's checkout over HTTP: buy TiH over Lightning, pay, get the
//! token. A real in-process cdk mint (TiH unit, `hashrate` melt) sells over
//! cdk's fake Lightning node, which marks each invoice paid on its own.
//!
//! Covers `POST /checkout/api/buy`'s refusals (amount, rail, pause,
//! capacity), the whole buy → poll → token flow, that polling again does
//! not mint twice, that the token checks out, and the small routes.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cdk::mint::{MintBuilder, MintMeltLimits, UnitConfig};
use cdk::nuts::{CurrencyUnit, PaymentMethod};
use cdk_fake_wallet::FakeWallet;
use hashu_cli::checkout::CheckoutState;
use hashu_cli::operator::{ControlledPricer, MintControls};
use hashu_cli::orders::{new_order_id, Order, OrderBook};
use hashu_core::redemption::RedemptionLedger;
use hashu_mint::capacity::{CapacityBook, MIN_PURCHASE_TIH};
use hashu_mint::lightning::add_lightning_issuance;
use hashu_mint::melt::{HashrateMelter, METHOD as HASHRATE};
use hashu_mint::onchain::{
    EsploraSource, OnchainConfig, OnchainPayments, XpubAccount, METHOD as ONCHAIN,
};
use hashu_mint::payment::{tih_unit, TihIssuer};
use hashu_mint::pool_allowlist::PoolAllowlist;
use hashu_mint::pricing::{PricingError, TihPricer};
use hashu_mint::tether::{
    FixedUsdtPrice, Stablecoin, TetherPayments, UsdtRail, UsdtSource, UsdtTransfer, METHOD as USDT,
};
use hashu_proxy::meter::HashrateMeter;
use hashu_proxy::ProxyMetrics;
use reqwest::StatusCode;
use serde_json::{json, Value};

const MAX_TIH: u64 = 1 << 20;
const ZPUB: &str = "zpub6rFR7y4Q2AijBEqTUquhVz398htDFrtymD9xYYfG1m4wAcvPhXNfE3EfH1r1ADqtfSdVCToUG868RvUUkgDKf31mGDtKsAYz2oz2AGutZYs";
const DEPOSIT: &str = "0x00000000000000000000000000000000000000aa";
const TOKEN_CONTRACT: &str = "0x7169D38820dfd117C3FA1f22a697dBA58d90BA06";

/// USDT transfers the test "sends": each poll hands out what is queued.
#[derive(Debug, Default)]
struct Transfers(Mutex<Vec<UsdtTransfer>>);

type PollResult = Result<(Vec<UsdtTransfer>, u64), cdk::cdk_payment::Error>;

impl UsdtSource for Transfers {
    // What `#[async_trait]` expands to, written out (no extra dependency).
    fn poll<'a, 'f>(
        &'a self,
        from_block: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = PollResult> + Send + 'f>>
    where
        'a: 'f,
        Self: 'f,
    {
        let batch = std::mem::take(&mut *self.0.lock().unwrap());
        let next = from_block.unwrap_or(100) + 1;
        Box::pin(async move { Ok((batch, next)) })
    }
}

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
    transfers: Arc<Transfers>,
    orders: Arc<OrderBook>,
    /// The on-chain rail's Esplora, kept running for the shop's life.
    _esplora: wiremock::MockServer,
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
    start_with(false).await
}

/// As [`start`], taking only encrypted pools when `encrypted_only`.
async fn start_with(encrypted_only: bool) -> Shop {
    start_with_pools(encrypted_only, PoolAllowlist::any()).await
}

/// As [`start_with`], redeeming only to `pools`.
async fn start_with_pools(encrypted_only: bool, pools: PoolAllowlist) -> Shop {
    let pools = Arc::new(pools);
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
    // USDT at $2.56 per PiH, watched through `transfers`.
    let transfers = Arc::new(Transfers::default());
    let usdt = Arc::new(ControlledPricer::own_price(
        Arc::new(FixedUsdtPrice {
            micro_per_pih: 2_560_000,
        }),
        controls.clone(),
    ));
    let rail = UsdtRail::new(Stablecoin::Usdt, 11_155_111, TOKEN_CONTRACT, DEPOSIT).unwrap();
    let payments = TetherPayments::new(rail, usdt.clone(), transfers.clone())
        .with_timing(Duration::from_secs(600), Duration::from_millis(100));
    b.add_payment_processor(
        tih_unit(),
        PaymentMethod::Custom(USDT.into()),
        MintMeltLimits::new(1, MAX_TIH),
        Arc::new(payments),
    )
    .await
    .unwrap();
    // On-chain to an xpub, watched through an Esplora that knows the tip
    // and no transactions: orders open and wait.
    let esplora = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/blocks/tip/height"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("900000"))
        .mount(&esplora)
        .await;
    wiremock::Mock::given(wiremock::matchers::path_regex("^/address/.*/txs$"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("[]"))
        .mount(&esplora)
        .await;
    let onchain = OnchainPayments::new(
        XpubAccount::parse(ZPUB, None, None).unwrap(),
        sats.clone(),
        Arc::new(EsploraSource::new(esplora.uri())),
        OnchainConfig {
            min_sats: 1,
            ..OnchainConfig::default()
        },
    );
    b.add_payment_processor(
        tih_unit(),
        PaymentMethod::Custom(ONCHAIN.into()),
        MintMeltLimits::new(1, MAX_TIH),
        Arc::new(onchain.clone()),
    )
    .await
    .unwrap();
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
    let mint_app = cdk_axum::create_mint_router(
        mint.clone(),
        vec![
            HASHRATE.to_string(),
            "bolt11".into(),
            USDT.into(),
            ONCHAIN.into(),
        ],
    )
    .await
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mint_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, mint_app).await });

    let orders = Arc::new(OrderBook::new());
    let meter = Arc::new(HashrateMeter::new(
        Arc::new(ProxyMetrics::default()),
        ledger.clone(),
        Duration::from_secs(60),
    ));
    let state = Arc::new(
        CheckoutState::new(
            mint_url.clone(),
            mint_url,
            controls.clone(),
            Some(sats),
            Some(usdt),
            vec!["bolt11".into(), USDT.into(), ONCHAIN.into()],
            1,
            MAX_TIH,
            ledger,
            mint,
            meter,
            orders.clone(),
        )
        .with_encrypted_pools_only(encrypted_only)
        .with_pool_allowlist(pools)
        .with_onchain(Some(onchain)),
    );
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
        transfers,
        orders,
        _esplora: esplora,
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
        .buy(json!({ "amount_tih": 2048, "method": "usdc" }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(v["error"]
        .as_str()
        .unwrap()
        .contains("does not sell over usdc"));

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
    // The mine's Stratum intake stays between it and its suppliers.
    assert!(info.get("stratum").is_none(), "{info}");
    // Nor does it say how much hashrate is rented or when that ends.
    assert!(info.get("rented_ths").is_none(), "{info}");
    assert!(info.get("capacity_ends_ms").is_none(), "{info}");
    // One price tier (not priced from planned rentals), at the headline.
    let tiers = info["price_tiers"].as_array().unwrap();
    assert_eq!(tiers.len(), 1, "{info}");
    assert!(tiers[0]["up_to_tih"].is_null());
    assert_eq!(tiers[0]["msat_per_pih"], info["msat_per_pih"]);

    // A token that isn't one.
    let (code, _) = shop
        .post(
            "/checkout/api/token",
            &json!({ "token": "hello" }).to_string(),
        )
        .await;
    assert!(code.is_client_error(), "{code}");
}

/// Buying over USDT: the quote asks for an exact (tagged) amount to the
/// deposit address; once that transfer is seen, the voucher is minted in
/// process.
#[tokio::test]
async fn buy_over_usdt() {
    let shop = start().await;
    let (code, v) = shop
        .buy(json!({ "amount_tih": 2048, "method": "usdt" }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["method"], "usdt");
    // $2.56 per PiH: 2 PiH is 5.12 USDT before the sub-cent tag.
    assert_eq!(v["price"], 5_120_000);
    let request = v["request"].as_str().unwrap();
    assert!(request.starts_with("ethereum:"), "{request}");
    let micro: u128 = request.rsplit_once("uint256=").unwrap().1.parse().unwrap();
    assert!((5_120_000..5_130_000).contains(&micro), "{micro}");
    let id = v["id"].as_str().unwrap().to_string();
    let (_, v) = shop.get(&format!("/checkout/api/buy/{id}")).await;
    assert_eq!(v["state"], "unpaid");

    shop.transfers.0.lock().unwrap().push(UsdtTransfer {
        tx_hash: "0xabc".into(),
        log_index: 0,
        block: 101,
        to: DEPOSIT.into(),
        value: micro,
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let issued = loop {
        let (code, v) = shop.get(&format!("/checkout/api/buy/{id}")).await;
        assert_eq!(code, StatusCode::OK, "{v}");
        if v["state"] == "issued" {
            break v;
        }
        assert!(Instant::now() < deadline, "never paid: {v}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let token = issued["token"].as_str().unwrap();
    let (code, t) = shop
        .post(
            "/checkout/api/token",
            &json!({ "token": token }).to_string(),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{t}");
    assert_eq!(t["amount_tih"], 2048);
}

/// What the redeem endpoints refuse before touching the token.
#[tokio::test]
async fn redeem_refuses_bad_requests() {
    let shop = start().await;
    let target =
        json!({ "pool_url": "stratum+tcp://pool.example:3333", "worker_name": "alice.rig" });
    let with = |extra: Value| {
        let mut v = target.clone();
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v.to_string()
    };
    let blank = json!({ "amount": 1, "id": "009a1f293253e41e", "B_": "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798" });
    for path in ["/checkout/api/redeem", "/api/redeem"] {
        let (code, _) = shop.post(path, "{nope").await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{path}");
        let (code, v) = shop.post(path, &with(json!({ "outputs": "x" }))).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{path}");
        assert!(v["error"].as_str().unwrap().contains("bad outputs"), "{v}");
        let many: Vec<Value> = (0..65).map(|_| blank.clone()).collect();
        let (code, v) = shop.post(path, &with(json!({ "outputs": many }))).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{path}");
        assert!(v["error"].as_str().unwrap().contains("at most 64"), "{v}");
        for bad in [json!("ABC"), json!("AB".repeat(32)), json!(7)] {
            let (code, v) = shop.post(path, &with(json!({ "stop_hash": bad }))).await;
            assert_eq!(code, StatusCode::BAD_REQUEST, "{path}");
            assert!(v["error"].as_str().unwrap().contains("stop_hash"), "{v}");
        }
    }
    let (code, v) = shop
        .post("/api/redeem", &with(json!({ "amount_tih": 0 })))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(
        v["error"].as_str().unwrap().contains("positive integer"),
        "{v}"
    );
    // No X-Cashu: 402 asking for the amount, as a NUT-18 request.
    let r = shop
        .http
        .post(format!("{}/api/redeem", shop.url))
        .header("content-type", "application/json")
        .body(with(json!({ "amount_tih": 2048 })))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PAYMENT_REQUIRED);
    // A token that isn't one is refused before anything is spent.
    let (code, _) = shop
        .post(
            "/checkout/api/redeem",
            &with(json!({ "token": "cashuBnotatoken" })),
        )
        .await;
    assert!(code.is_client_error(), "{code}");
}

/// The order page and the redeemer's stop button, before the mint has
/// opened the redemption behind the order.
#[tokio::test]
async fn order_page_and_stop_key() {
    use sha2::{Digest, Sha256};
    let shop = start().await;
    let secret = [7u8; 32];
    let with_key = new_order_id();
    let without_key = new_order_id();
    let order = |order_id: &str, stop_hash: Option<String>| Order {
        order_id: order_id.into(),
        redemption_id: hashu_core::redemption::RedemptionId::from_bytes(rand::random()),
        quote_id: "q".into(),
        created_ms: 0,
        with_change: false,
        finalized: false,
        stop_hash,
    };
    shop.orders
        .insert(order(&with_key, Some(hex::encode(Sha256::digest(secret)))));
    shop.orders.insert(order(&without_key, None));
    let shop = &shop;

    let (code, v) = shop.get(&format!("/checkout/api/order/{with_key}")).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["state"], "opening");
    assert_eq!(v["can_stop"], true);
    for id in ["not-an-order", &new_order_id()] {
        let (code, _) = shop.get(&format!("/checkout/api/order/{id}")).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        let (code, _) = shop
            .post(&format!("/checkout/api/order/{id}/stop"), "{}")
            .await;
        assert_eq!(code, StatusCode::NOT_FOUND);
    }

    let stop = |id: &str, body: Value| {
        let path = format!("/checkout/api/order/{id}/stop");
        let body = body.to_string();
        async move { shop.post(&path, &body).await }
    };
    let (code, _) = stop(&without_key, json!({ "stop_secret": hex::encode(secret) })).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "no stop key");
    let (code, _) = stop(&with_key, json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "no secret");
    let (code, _) = stop(&with_key, json!({ "stop_secret": hex::encode([8u8; 32]) })).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "wrong secret");
    let (code, v) = stop(&with_key, json!({ "stop_secret": hex::encode(secret) })).await;
    assert_eq!(code, StatusCode::CONFLICT, "still opening: {v}");
}

/// The pool check refuses before dialing anything: a URL that isn't a
/// pool, no worker, or a pool on the mint's own network.
#[tokio::test]
async fn pool_check_refuses_before_dialing() {
    let shop = &start().await;
    let check =
        |v: Value| async move { shop.post("/checkout/api/pool-check", &v.to_string()).await };
    let (code, v) = check(json!({ "pool_url": "http://pool.example", "worker_name": "w" })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(
        v["error"].as_str().unwrap().contains("pool_url must be"),
        "{v}"
    );
    let (code, v) = check(json!({ "pool_url": "stratum+tcp://pool.example:3333" })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().contains("worker_name"), "{v}");
    for url in [
        "stratum+tcp://127.0.0.1:3333",
        "stratum+tcp://localhost:3333",
        "stratum+tcp://10.0.0.1:3333",
    ] {
        let (code, v) = check(json!({ "pool_url": url, "worker_name": "w" })).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{url}: {v}");
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .contains("not a public address"),
            "{url}: {v}"
        );
    }
    let (code, v) = check(
        json!({ "pool_url": "stratum+tcp://does-not-exist.invalid:3333", "worker_name": "w" }),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
}

/// A token with one made-up proof, in `unit`, from a keyset this mint
/// doesn't have (a v2 id, so the token carries only its short form).
fn fake_token(unit: &str) -> String {
    use cdk::nuts::{Id, Proof, PublicKey, Token};
    use std::str::FromStr;
    let proof = Proof::new(
        cdk::Amount::from(8),
        Id::from_str(&format!("01{}", "ab".repeat(32))).unwrap(),
        cdk::secret::Secret::generate(),
        PublicKey::from_hex("0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
            .unwrap(),
    );
    let unit = match unit {
        "sat" => CurrencyUnit::Sat,
        u => CurrencyUnit::Custom(u.into()),
    };
    Token::new(
        cdk::mint_url::MintUrl::from_str("https://elsewhere.example").unwrap(),
        vec![proof],
        None,
        unit,
    )
    .to_string()
}

#[tokio::test]
async fn tokens_and_redemptions_that_cant_be_used() {
    let shop = start().await;
    let check = |t: String| {
        let shop = &shop;
        async move {
            shop.post("/checkout/api/token", &json!({ "token": t }).to_string())
                .await
        }
    };
    for (token, issue) in [
        ("  ".to_string(), "empty"),
        (fake_token("sat"), "not_tih"),
        (fake_token("tih"), "wrong_mint"),
    ] {
        let (code, v) = check(token).await;
        assert!(code.is_client_error(), "{issue}: {code} {v}");
        assert!(v.to_string().contains(issue), "{issue}: {v}");
    }

    // Redemption routes: bad ids, unknown ids, missing keys.
    let unknown = "00".repeat(16);
    for path in [
        "/checkout/api/redemption/xyz".to_string(),
        format!("/checkout/api/redemption/{unknown}"),
    ] {
        let (code, _) = shop.get(&path).await;
        assert!(code.is_client_error(), "{path}: {code}");
    }
    for (path, want) in [
        (
            "/checkout/api/redemption/xyz/stop".to_string(),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("/checkout/api/redemption/{unknown}/fly"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/checkout/api/redemption/{unknown}/stop"),
            StatusCode::NOT_FOUND,
        ),
        (
            "/checkout/api/order/xyz/stop".to_string(),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (code, v) = shop.post(&path, "{}").await;
        assert_eq!(code, want, "{path}: {v}");
    }

    // Redeem: backup pools must be a list of usable pools, a worker is needed.
    let target = json!({ "pool_url": "stratum+tcp://pool.example:3333", "worker_name": "alice.rig", "token": fake_token("tih") });
    let with = |k: &str, x: Value| {
        let mut v = target.clone();
        v[k] = x;
        v.to_string()
    };
    for (body, says) in [
        (with("fallback_pools", json!("x")), "fallback_pools"),
        (
            with("fallback_pools", json!([{ "pool_url": "http://x", "worker_name": "w" }])),
            "backup pool 1",
        ),
        (
            with(
                "fallback_pools",
                json!((0..20)
                    .map(|i| json!({ "pool_url": format!("stratum+tcp://p{i}.example:3333"), "worker_name": "w" }))
                    .collect::<Vec<_>>()),
            ),
            "at most",
        ),
        (with("worker_name", json!("  ")), "worker"),
    ] {
        let (code, v) = shop.post("/checkout/api/redeem", &body).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{says}: {v}");
        assert!(v.to_string().contains(says), "{says}: {v}");
    }
}

/// A mine that takes only encrypted pools refuses a redemption request to
/// a plain Stratum pool, or with a plain fallback, and takes a TLS one.
#[tokio::test]
async fn encrypted_only_mines_refuse_plain_pools_in_requests() {
    let shop = start_with(true).await;
    let req = |v: Value| {
        let shop = &shop;
        async move {
            shop.post("/checkout/api/redeem-request", &v.to_string())
                .await
        }
    };
    let (code, v) = req(json!({
        "pool_url": "stratum+tcp://pool.example:3333", "worker_name": "w", "amount_tih": 2048
    }))
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    let (code, v) = req(json!({
        "pool_url": "stratum+ssl://pool.example:443", "worker_name": "w", "amount_tih": 2048,
        "fallback_pools": [{ "pool_url": "stratum+tcp://other.example:3333", "worker_name": "w" }]
    }))
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("other.example"), "{v}");
    let (code, v) = req(json!({
        "pool_url": "stratum+ssl://pool.example:443", "worker_name": "w", "amount_tih": 2048
    }))
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");
}

/// A mine with a pool list says which pools it takes, and refuses others
/// in redemption requests (main or backup) and pool checks, without
/// dialing them.
#[tokio::test]
async fn listed_pools_only_mines_refuse_other_pools() {
    let shop = start_with_pools(false, PoolAllowlist::parse("known").unwrap()).await;
    let (code, info) = shop.get("/checkout/api/info").await;
    assert_eq!(code, StatusCode::OK);
    let listed = info["redeem_pools"].as_array().unwrap();
    assert!(listed.iter().any(|p| p == "mine.ocean.xyz"), "{info}");

    let req = |v: Value| {
        let shop = &shop;
        async move {
            shop.post("/checkout/api/redeem-request", &v.to_string())
                .await
        }
    };
    let (code, v) = req(json!({
        "pool_url": "stratum+tcp://mine.hashu.io:3333", "worker_name": "w", "amount_tih": 2048
    }))
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v.to_string().contains("doesn't redeem to mine.hashu.io"),
        "{v}"
    );
    let (code, v) = req(json!({
        "pool_url": "stratum+tcp://mine.ocean.xyz:3334", "worker_name": "w", "amount_tih": 2048,
        "fallback_pools": [{ "pool_url": "stratum+tcp://other.example:3333", "worker_name": "w" }]
    }))
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    assert!(v.to_string().contains("other.example"), "{v}");
    let (code, v) = req(json!({
        "pool_url": "stratum+tcp://mine.ocean.xyz:3334", "worker_name": "w", "amount_tih": 2048
    }))
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");

    // Refused before any dial: this host doesn't even resolve.
    let (code, v) = shop
        .post(
            "/checkout/api/pool-check",
            &json!({ "pool_url": "stratum+tcp://nowhere.invalid:3333", "worker_name": "w" })
                .to_string(),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["refused"], true, "{v}");
    assert_eq!(v["ok"], false, "{v}");
    assert!(v["refusal"].as_str().unwrap().contains("nowhere.invalid"));
}

/// A mine without a pool list says so with `redeem_pools: null`.
#[tokio::test]
async fn mines_without_a_pool_list_take_any_pool() {
    let shop = start().await;
    let (_, info) = shop.get("/checkout/api/info").await;
    assert!(info["redeem_pools"].is_null(), "{info}");
}

/// Buying on-chain: the order gets a fresh address of the mine's xpub and
/// its status shows what that address has received so far.
#[tokio::test]
async fn buy_on_chain_shows_the_address_progress() {
    let shop = start().await;
    let (code, v) = shop
        .buy(json!({ "amount_tih": 1024, "method": "btc" }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let request = v["request"].as_str().unwrap();
    assert!(request.starts_with("bitcoin:bc1q"), "{request}");
    let id = v["id"].as_str().unwrap().to_string();
    let (code, v) = shop.get(&format!("/checkout/api/buy/{id}")).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["state"], "unpaid", "{v}");
    let progress = &v["onchain"];
    assert!(
        progress["address"].as_str().unwrap().starts_with("bc1q"),
        "{v}"
    );
    assert_eq!(progress["received_sats"], 0, "{v}");
    assert_eq!(progress["amount_sats"], 10_240, "{v}");
}
