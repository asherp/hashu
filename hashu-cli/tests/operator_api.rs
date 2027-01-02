//! The operator API on the control port, over HTTP, as `hashu mint run`
//! serves it: a real in-process cdk mint (TiH unit, `hashrate` melt, fake
//! Lightning rail) behind [`hashu_cli::operator::router`] with its login
//! guard.
//!
//! Covers what the unit tests do not: each handler's answers and input
//! checks, that `GET /status` leaves out buyers' pools without a login, that
//! the API itself needs one, and that settings changed in the GUI are saved.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cdk::mint::{MintBuilder, MintMeltLimits, UnitConfig};
use cdk::nuts::{CurrencyUnit, PaymentMethod};
use cdk_fake_wallet::FakeWallet;
use hashu_cli::checkout::CheckoutState;
use hashu_cli::mrr_sync::MrrSync;
use hashu_cli::nicehash_settings::NiceHashSettings;
use hashu_cli::operator::{
    router, ControlledPricer, DaemonInfo, MintControls, OperatorState, MAX_MARKUP_BPS,
    MAX_TEST_MINT_TIH,
};
use hashu_cli::operator_auth::OperatorAuth;
use hashu_cli::orders::OrderBook;
use hashu_cli::reliability::Reliability;
use hashu_cli::supply::SupplyHistory;
use hashu_core::epoch::{EpochClock, Supply};
use hashu_core::redemption::{Redemption, RedemptionId, RedemptionLedger};
use hashu_mint::capacity::CapacityBook;
use hashu_mint::epoch::{Epochs, PlanInput};
use hashu_mint::lightning::add_lightning_issuance;
use hashu_mint::melt::{HashrateMelter, METHOD as HASHRATE};
use hashu_mint::payment::{tih_unit, TihIssuer};
use hashu_mint::pricing::{PricingError, TihPricer};
use hashu_mint::reliability::PublishConfig;
use hashu_proxy::audit::ShareAudit;
use hashu_proxy::control::ControlState;
use hashu_proxy::meter::HashrateMeter;
use hashu_proxy::ProxyMetrics;
use reqwest::StatusCode;
use serde_json::{json, Value};

const USER: &str = "operator";
const PASSWORD: &str = "correct horse";

#[derive(Debug)]
struct TenSatsPerTih;
impl TihPricer for TenSatsPerTih {
    fn price(&self, amount_tih: u64) -> Result<u64, PricingError> {
        Ok(amount_tih * 10)
    }
}

struct Api {
    url: String,
    http: reqwest::Client,
    ledger: Arc<RedemptionLedger>,
    controls: Arc<MintControls>,
    /// The mint's own URL, its epochs (when on) and keys database.
    mint_url: String,
    epochs: Option<Arc<Epochs>>,
    keys: Arc<cdk_sqlite::MintSqliteDatabase>,
    mint: Arc<cdk::Mint>,
    /// Bearer token, with login on.
    token: Option<String>,
    /// The mine's ehash store and its wallets at other mints.
    ehash: Arc<hashu_cli::ehash_swap::EhashInbox>,
    wallets: Arc<hashu_cli::sat_mints::SatInbox>,
    /// The checkout's state, to give it a proxy router.
    checkout: Arc<CheckoutState>,
    meter: Arc<HashrateMeter>,
}

impl Api {
    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let r = self.http.request(method, format!("{}{path}", self.url));
        match &self.token {
            Some(t) => r.bearer_auth(t),
            None => r,
        }
    }
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        answer(self.req(reqwest::Method::GET, path)).await
    }
    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        answer(
            self.req(reqwest::Method::POST, path)
                .header("content-type", "application/json")
                .body(body.to_string()),
        )
        .await
    }
}

async fn answer(r: reqwest::RequestBuilder) -> (StatusCode, Value) {
    let r = r.send().await.unwrap();
    let code = r.status();
    let text = r.text().await.unwrap();
    (
        code,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

/// A whole mint and its operator API on loopback ports. `login` turns the
/// operator login on; `settings` is where the GUI's settings are saved.
async fn start(login: bool, settings: Option<&Path>) -> Api {
    start_with(login, settings, None).await
}

/// As [`start`], with the reliability record (direct messages, sending
/// hashes) and supply history on, keeping the record under `records`
/// and publishing to `relays`.
async fn start_with(login: bool, settings: Option<&Path>, records: Option<(&Path, &str)>) -> Api {
    start_full(login, settings, records, "http://127.0.0.1:9", false).await
}

/// As [`start_with`], asking MRR at `mrr_base`. `epochs`: date hashes
/// to difficulty epochs (#126), the chain in epoch 10 and 1 TH/s planned.
async fn start_full(
    login: bool,
    settings: Option<&Path>,
    records: Option<(&Path, &str)>,
    mrr_base: &str,
    epochs: bool,
) -> Api {
    start_core(login, settings, records, mrr_base, epochs, None).await
}

/// As [`start_full`], with a proxy router behind the control state.
async fn start_core(
    login: bool,
    settings: Option<&Path>,
    records: Option<(&Path, &str)>,
    mrr_base: &str,
    epochs: bool,
    proxy: Option<Arc<hashu_proxy::router::Router>>,
) -> Api {
    let ledger = Arc::new(RedemptionLedger::new());
    let mut b = MintBuilder::new(Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()));
    b.configure_unit(
        tih_unit(),
        UnitConfig {
            amounts: denoms(),
            input_fee_ppk: 0,
        },
    )
    .unwrap();
    b.add_payment_processor(
        tih_unit(),
        PaymentMethod::Custom(HASHRATE.into()),
        MintMeltLimits::new(1, MAX_TEST_MINT_TIH),
        Arc::new(HashrateMelter::new(ledger.clone()).with_min_tih(1)),
    )
    .await
    .unwrap();
    // Sell uncapped: there are no rentals in a test.
    let capacity = Arc::new(CapacityBook::new());
    capacity.set_limit(Some(false));
    let controls = Arc::new(MintControls::with_capacity(0, capacity.clone()));
    if let Some(p) = settings {
        controls.persist_to(p.to_path_buf()).unwrap();
    }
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
        2,
        CurrencyUnit::Sat,
    );
    let issuer = TihIssuer::new(sats.clone(), Arc::new(node), CurrencyUnit::Sat);
    let b = add_lightning_issuance(b, issuer, MintMeltLimits::new(1, MAX_TEST_MINT_TIH))
        .await
        .unwrap();
    let seed: [u8; 64] = std::array::from_fn(|_| rand::random());
    let keys = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let mint = Arc::new(b.build_with_seed(keys.clone(), &seed).await.unwrap());
    mint.start().await.unwrap();
    let epochs = if epochs {
        let e = Arc::new(Epochs::open(&seed, denoms(), None).unwrap());
        e.set_clock(EpochClock::new(10 * 2016 + 100));
        e.set_plan_inputs(Arc::new(|| PlanInput {
            supply: vec![Supply {
                ths: 1.0,
                hours_left: None,
            }],
            carried_tih: 0.0,
            horizon_hours: 168.0 + 3.0 * 336.0,
        }));
        e.sync(&mint, keys.as_ref()).await.unwrap();
        Some(e)
    } else {
        None
    };

    let mint_app =
        cdk_axum::create_mint_router(mint.clone(), vec![HASHRATE.to_string(), "bolt11".into()])
            .await
            .unwrap();
    let mint_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mint_url = format!("http://{}", mint_listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(mint_listener, mint_app).await });

    let metrics = Arc::new(ProxyMetrics::default());
    let meter = Arc::new(HashrateMeter::new(
        metrics.clone(),
        ledger.clone(),
        Duration::from_secs(60),
    ));
    let meter_out = meter.clone();
    let wallets = Arc::new(
        hashu_cli::sat_mints::SatInbox::in_memory(&[1u8; 64])
            .await
            .unwrap(),
    );
    let ehash = Arc::new(hashu_cli::ehash_swap::EhashInbox::open(None).unwrap());
    let checkout = Arc::new(
        CheckoutState::new(
            mint_url.clone(),
            mint_url.clone(),
            controls.clone(),
            Some(sats.clone()),
            None,
            vec!["bolt11".into()],
            1,
            MAX_TEST_MINT_TIH,
            ledger.clone(),
            mint.clone(),
            meter.clone(),
            Arc::new(OrderBook::new()),
        )
        .with_epochs(epochs.clone())
        .with_sat_inbox(wallets.clone())
        .with_ehash_inbox(ehash.clone()),
    );
    let auth = if login {
        let hash = bcrypt::hash(PASSWORD, 4).unwrap();
        OperatorAuth::with_password_hash(USER, &hash).unwrap()
    } else {
        OperatorAuth::open()
    };
    let mrr = MrrSync::start(
        capacity,
        mrr_base.into(),
        Duration::from_secs(60),
        None,
        None,
    )
    .unwrap();
    let (reliability, supply) = match records {
        Some((dir, relays)) => (
            Some(
                Reliability::open(
                    dir,
                    &mint_url,
                    PublishConfig::parse(relays, ""),
                    ledger.clone(),
                    Arc::new(|_: &str| 0.0),
                    None,
                )
                .unwrap(),
            ),
            Some(Arc::new(SupplyHistory::in_memory())),
        ),
        None => (None, None),
    };
    let (mint_out, mint_url_out) = (mint.clone(), mint_url.clone());
    let state = Arc::new(OperatorState {
        mint,
        control: ControlState {
            ledger: ledger.clone(),
            metrics,
            default_upstream: "stratum+tcp://home.example:3333".into(),
            audit: Arc::new(ShareAudit::new()),
            allow_open: false,
            router: proxy,
        },
        meter,
        controls: controls.clone(),
        sats: Some(sats),
        usdt: None,
        info: DaemonInfo {
            name: "test".into(),
            mint_listen: mint_url.clone(),
            mint_url: Some(mint_url),
            rails: vec!["lightning".into()],
            min_redeem_tih: 1,
            max_tih: MAX_TEST_MINT_TIH,
            ..Default::default()
        },
        started_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64,
        checkout: checkout.clone(),
        waitlist: None,
        mrr,
        autorent: Some(Arc::new(
            hashu_cli::autorent::AutoRent::load(
                None,
                hashu_mint::oracle::mrr::MrrClient::with_base(mrr_base.into(), "sha256ab".into()),
                Arc::new(|| None),
                Some("stratum+tcp://mine.example:3335".into()),
            )
            .unwrap(),
        )),
        nicehash: Arc::new(NiceHashSettings::load(mrr_base.into(), None, None).unwrap()),
        auth: Arc::new(auth),
        planner: None,
        reliability,
        supply,
        telemetry: None,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await });

    Api {
        url,
        mint_url: mint_url_out,
        http: reqwest::Client::new(),
        ledger,
        controls,
        epochs,
        keys,
        mint: mint_out,
        token: None,
        ehash,
        wallets,
        checkout,
        meter: meter_out,
    }
}

fn denoms() -> Vec<u64> {
    (0..23).map(|i| 1u64 << i).collect()
}

/// Sign in as the Hashu Operator app does and keep the bearer token.
async fn sign_in(api: &mut Api) {
    let (code, v) = api
        .post(
            "/api/session",
            json!({ "user": USER, "password": PASSWORD }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    api.token = Some(v["token"].as_str().unwrap().to_string());
}

fn open_redemption(ledger: &RedemptionLedger) -> String {
    let id = RedemptionId::from_bytes([9; 16]);
    ledger
        .open(Redemption::new(
            id,
            2,
            "stratum+tcp://buyer-pool.example:3333".into(),
            "buyer.rig1".into(),
        ))
        .unwrap();
    id.to_string()
}

#[tokio::test]
async fn public_status_hides_buyers_pools_until_signed_in() {
    let mut api = start(true, None).await;
    open_redemption(&api.ledger);

    // The MDK app's public poll: the redemption is there, its pool is not.
    let (code, v) = api.get("/status").await;
    assert_eq!(code, StatusCode::OK);
    let r = &v["redemptions"][0];
    assert_eq!(r["state"], "pending");
    assert!(r.get("pool_url").is_none(), "{v}");
    assert!(r.get("worker_name").is_none(), "{v}");
    assert!(!v.to_string().contains("buyer-pool.example"));
    assert!(!v.to_string().contains("buyer.rig1"));
    // That poll straight to the control port keeps the count the deploy
    // script waits on.
    assert_eq!(v["active_redemptions"], 1);

    // Through the public proxy: only the build and the hashrate, nothing
    // about redemptions.
    let (code, p) = answer(
        api.req(reqwest::Method::GET, "/status")
            .header("x-forwarded-for", "203.0.113.7"),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(p.get("redemptions").is_none(), "{p}");
    assert!(p.get("active_redemptions").is_none(), "{p}");
    assert!(p.get("metrics").is_none(), "{p}");
    assert!(p.get("hashrate_hs").is_some(), "{p}");
    assert!(p.get("available_hashrate_hs").is_some(), "{p}");
    assert!(p["version"].is_string(), "{p}");

    // The operator sees them.
    sign_in(&mut api).await;
    let (code, v) = api.get("/status").await;
    assert_eq!(code, StatusCode::OK);
    let r = &v["redemptions"][0];
    assert_eq!(r["pool_url"], "stratum+tcp://buyer-pool.example:3333");
    assert_eq!(r["worker_name"], "buyer.rig1");
    // Signed in through the proxy too.
    let (_, v) = answer(
        api.req(reqwest::Method::GET, "/status")
            .header("x-forwarded-for", "203.0.113.7"),
    )
    .await;
    assert_eq!(v["active_redemptions"], 1, "{v}");
}

#[tokio::test]
async fn operator_api_needs_a_login() {
    let mut api = start(true, None).await;
    open_redemption(&api.ledger);
    for path in [
        "/api/operator",
        "/api/capacity",
        "/api/mrr",
        "/api/nicehash",
        "/api/hashrate",
        "/api/hashrate/history",
    ] {
        assert_eq!(api.get(path).await.0, StatusCode::UNAUTHORIZED, "{path}");
    }
    let (code, _) = api
        .post("/api/controls", json!({ "issuance_paused": true }))
        .await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);
    assert!(!api.controls.issuance_paused());
    let (code, _) = api.post("/api/test-mint", json!({ "amount_tih": 4 })).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);

    // A wrong password gets no token.
    let (code, _) = api
        .post("/api/session", json!({ "user": USER, "password": "nope" }))
        .await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);

    sign_in(&mut api).await;
    let (code, v) = api.get("/api/operator").await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["login"], true);
    assert_eq!(v["mint"]["name"], "test");
    assert_eq!(v["build"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(v["build"]["commit"].is_string() || v["build"]["commit"].is_null());
    assert_eq!(v["obligations"]["open_redemptions"], 1);
    assert_eq!(v["redemptions"][0]["worker_name"], "buyer.rig1");
}

#[tokio::test]
async fn cross_site_posts_are_refused_even_with_login_off() {
    let api = start(false, None).await;
    let (code, _) = answer(
        api.req(reqwest::Method::POST, "/api/controls")
            .header("sec-fetch-site", "cross-site")
            .header("content-type", "text/plain")
            .body(r#"{"issuance_paused":true}"#),
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    assert!(!api.controls.issuance_paused());
}

#[tokio::test]
async fn controls_change_price_and_pause_and_are_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("operator-settings.json");
    let api = start(false, Some(&path)).await;

    let (code, v) = api
        .post(
            "/api/controls",
            json!({ "issuance_paused": true, "markup_bps": 500, "heat_j_per_th": 20.0,
                    "epoch_end_pause_hours": 12.0 }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["epoch_end_pause_hours"], 12.0);
    // No epochs on this mine: nothing closes.
    assert_eq!(v["current_epoch_closed"], Value::Null);
    assert_eq!(v["issuance_paused"], true);
    assert_eq!(v["markup_bps"], 500);
    assert_eq!(v["heat_j_per_th"], 20.0);
    assert!(api.controls.issuance_paused());

    // Fixed price: needs a price, then sells at it.
    let (code, _) = api
        .post("/api/controls", json!({ "price_source": "fixed" }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, v) = api
        .post(
            "/api/controls",
            json!({ "price_source": "fixed", "fixed_msat_per_pih": 600.0 }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["price_source"], "fixed");
    assert_eq!(v["fixed_msat_per_pih"], 600.0);
    // No market source on this mine.
    let (code, v) = api
        .post("/api/controls", json!({ "price_source": "market" }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(v["error"]
        .as_str()
        .unwrap()
        .contains("no market price source"));
    // Rental cost + markup: no rental here, so no rental price yet.
    let (code, v) = api
        .post("/api/controls", json!({ "price_source": "rental" }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["price_source"], "rental");
    assert!(v["rental_msat_per_pih"].is_null());
    // Planned + markup: no planner here, so no planned price yet.
    let (code, v) = api
        .post("/api/controls", json!({ "price_source": "planned" }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["price_source"], "planned");
    assert!(v["planned_msat_per_pih"].is_null());
    let (code, v) = api
        .post("/api/controls", json!({ "price_source": "cheap" }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().contains("planned"));
    let (code, _) = api
        .post("/api/controls", json!({ "price_source": "fixed" }))
        .await;
    assert_eq!(code, StatusCode::OK);

    // Saved for the next start, and a restart reads them back.
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["issuance_paused"], true);
    assert_eq!(saved["markup_bps"], 500);
    assert_eq!(saved["price_source"], "fixed");
    assert_eq!(saved["fixed_msat_per_pih"], 600.0);
    let restarted = MintControls::new(0);
    restarted.persist_to(path.clone()).unwrap();
    assert!(restarted.issuance_paused());
    assert_eq!(restarted.markup_bps(), 500);
    assert_eq!(restarted.fixed_msat_per_pih(), Some(600.0));
    assert_eq!(restarted.epoch_end_pause_hours(), 12.0);

    let (code, v) = api
        .post("/api/controls", json!({ "issuance_paused": false }))
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["issuance_paused"], false);
}

#[tokio::test]
async fn controls_refuse_bad_input_and_change_nothing() {
    let api = start(false, None).await;
    let refused = [
        json!({ "markup_bps": MAX_MARKUP_BPS + 1 }),
        json!({ "markup_bps": 1.5 }),
        json!({ "heat_j_per_th": 0.0 }),
        json!({ "heat_j_per_th": "lots" }),
        json!({ "price_source": "cheap" }),
        json!({ "fixed_msat_per_pih": 0.0 }),
        json!({ "fixed_msat_per_pih": "600" }),
        json!({ "issuance_paused": "yes" }),
        json!({ "epoch_end_pause_hours": -1.0 }),
        json!({ "epoch_end_pause_hours": 400.0 }),
        json!({ "epoch_end_pause_hours": "a day" }),
    ];
    for body in refused {
        let (code, v) = api.post("/api/controls", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body} -> {v}");
        assert!(v["error"].is_string(), "{body} -> {v}");
    }
    let (code, _) = answer(
        api.req(reqwest::Method::POST, "/api/controls")
            .body("not json"),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);

    assert_eq!(api.controls.markup_bps(), 0);
    assert!(!api.controls.issuance_paused());
    assert_eq!(api.controls.fixed_msat_per_pih(), None);
    assert_eq!(api.controls.epoch_end_pause_hours(), 24.0);
}

#[tokio::test]
async fn test_mint_issues_a_token_even_while_paused() {
    let api = start(false, None).await;
    for amount in [
        json!(0),
        json!(MAX_TEST_MINT_TIH + 1),
        json!("4"),
        Value::Null,
    ] {
        let (code, _) = api
            .post("/api/test-mint", json!({ "amount_tih": amount }))
            .await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{amount}");
    }

    api.controls.set_issuance_paused(true);
    let (code, v) = api.post("/api/test-mint", json!({ "amount_tih": 5 })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert!(v["token"].as_str().unwrap().starts_with("cashuB"), "{v}");
    assert_eq!(v["amount_tih"], 5);
    // Still paused for buyers afterwards.
    assert!(api.controls.issuance_paused());

    // It counts as issued: the dashboard owes it.
    let (_, o) = api.get("/api/operator").await;
    assert_eq!(o["obligations"]["test_minted_tih"], 5, "{o}");
    assert_eq!(o["obligations"]["tih_in_circulation"], 5, "{o}");
}

#[tokio::test]
async fn capacity_takes_rentals_and_checks_input() {
    let api = start(false, None).await;
    let (code, v) = api
        .post(
            "/api/capacity",
            json!({ "rentals": [{ "ths": 2.0, "hours": 1, "label": "rig" }], "limit": true }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["rented_ths"], 2.0);
    assert_eq!(v["limit"], true);
    assert!(v["capacity_tih"].as_f64().unwrap() > 0.0);
    let (code, g) = api.get("/api/capacity").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(g["rented_ths"], 2.0);

    for body in [
        json!({ "rentals": "2 TH/s" }),
        json!({ "rentals": [{ "hours": 1 }] }),
        json!({ "rentals": [{ "ths": 1 }] }),
        json!({ "limit": "on" }),
        json!({ "live_horizon_hours": "two" }),
    ] {
        let (code, v) = api.post("/api/capacity", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body} -> {v}");
    }
    let (code, _) = answer(api.req(reqwest::Method::POST, "/api/capacity").body("{")).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn mrr_plan_track_and_hashrate_answer_without_their_services() {
    let api = start(false, None).await;

    let (code, v) = api.get("/api/mrr").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["connected"], false);
    // A filter change needs a running key; half a key is refused.
    let (code, _) = api.post("/api/mrr", json!({ "rental_ids": ["1"] })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, _) = api.post("/api/mrr", json!({ "key": "k" })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, _) = api
        .post(
            "/api/mrr",
            json!({ "key": "k", "secret": "s", "rental_ids": [{}] }),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, v) = api.post("/api/mrr", json!({ "disconnect": true })).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["connected"], false);
    assert!(v["workers"].as_object().unwrap().is_empty());
    // Naming rental workers needs MRR connected.
    let (code, v) = api.post("/api/mrr/name-workers", json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"], "MRR isn't connected.");

    // Epochs are off, so no planner.
    assert_eq!(api.get("/api/plan").await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        api.post("/api/plan", json!({ "epochs": {} })).await.0,
        StatusCode::NOT_FOUND
    );

    assert_eq!(api.get("/api/track").await.0, StatusCode::NOT_FOUND);
    assert_eq!(api.get("/api/track?id=nope").await.0, StatusCode::NOT_FOUND);

    let (code, v) = api.get("/api/hashrate?since=0").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["window_s"], 60.0);
    assert!(v["samples"].is_array());

    // Longer spans: without an ops database, the meter's hour, one
    // sample per step.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let base = now / 60_000 * 60_000 - 180_000;
    for k in 0..6 {
        api.meter.sample_at(base + k * 30_000);
    }
    let (code, v) = api
        .get(&format!("/api/hashrate/history?from={base}&step=60"))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["step_s"], 60.0);
    let ts: Vec<u64> = v["samples"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["t_ms"].as_u64().unwrap())
        .collect();
    assert_eq!(ts, vec![base, base + 60_000, base + 120_000]);
    assert!(v["sessions"].is_array());
    // A span past what is kept is cut to it, and the step raised to fit.
    let (_, v) = api.get("/api/hashrate/history?from=0&step=0.001").await;
    assert!(v["from_ms"].as_u64().unwrap() >= now - 30 * 86_400_000);
    assert!(v["step_s"].as_f64().unwrap() >= 30.0 * 86_400.0 / 3_000.0 - 1.0);

    // The rest of the control API answers through the fallback.
    let (code, v) = api.get("/status").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["default_upstream"], "stratum+tcp://home.example:3333");
}

/// A public key the inbox accepts (the secp256k1 generator, x only).
const PEER: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

#[tokio::test]
async fn supply_and_send_hashes_with_the_record_on() {
    let tmp = tempfile::tempdir().unwrap();
    let api = start_with(false, None, Some((tmp.path(), ""))).await;

    let (code, v) = api.get("/api/supply").await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert!(v["tih_per_thh"].as_f64().unwrap() > 0.0, "{v}");
    assert!(v["rows"].is_array() && v["mined"].is_array(), "{v}");
    assert!(v.get("live").is_some(), "{v}");

    let (code, v) = api.get("/api/inbox").await;
    assert_eq!(code, StatusCode::OK, "{v}");

    let send = |body: Value| api.post("/api/inbox/send-hashes", body);
    for (body, says) in [
        (json!({ "peer": "nobody", "amount_tih": 4 }), "peer"),
        (json!({ "peer": PEER }), "amount_tih"),
        (json!({ "peer": PEER, "amount_tih": 0 }), "amount_tih"),
        (
            json!({ "peer": PEER, "amount_tih": MAX_TEST_MINT_TIH + 1 }),
            "amount_tih",
        ),
        (
            json!({ "peer": PEER, "amount_tih": 4, "note": "x".repeat(1001) }),
            "note",
        ),
        // No relays: refused before anything is minted.
        (json!({ "peer": PEER, "amount_tih": 4 }), "relays"),
    ] {
        let (code, v) = send(body).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
        assert!(v["error"].as_str().unwrap().contains(says), "{v}");
    }
}

#[tokio::test]
async fn send_hashes_hands_back_the_token_when_no_relay_takes_it() {
    let tmp = tempfile::tempdir().unwrap();
    // Nothing listens on port 9.
    let api = start_with(false, None, Some((tmp.path(), "ws://127.0.0.1:9"))).await;
    for (amount, note) in [(1536, ""), (12, "for the rig")] {
        let (code, v) = api
            .post(
                "/api/inbox/send-hashes",
                json!({ "peer": PEER, "amount_tih": amount, "note": note }),
            )
            .await;
        assert_eq!(code, StatusCode::BAD_GATEWAY, "{v}");
        assert!(v["error"].as_str().unwrap().contains("minted"), "{v}");
        assert_eq!(v["amount_tih"], amount);
        let token: cdk::nuts::Token = v["token"].as_str().unwrap().parse().unwrap();
        let memo = token.memo().clone().unwrap();
        if note.is_empty() {
            assert!(memo.starts_with("1.5 PiH (1,536 TiH) of hashes"), "{memo}");
        } else {
            assert_eq!(memo, note);
        }
    }
}

#[tokio::test]
async fn send_hashes_delivers_through_a_relay() {
    let relay = hashu_mint::testing::FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let api = start_with(false, None, Some((tmp.path(), relay.url.as_str()))).await;
    let (code, v) = api
        .post(
            "/api/inbox/send-hashes",
            json!({ "peer": PEER, "amount_tih": 8, "note": "thanks" }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["amount_tih"], 8);
    assert!(v["token"].as_str().unwrap().starts_with("cashuB"));
    assert_eq!(relay.events().len(), 1, "one gift wrap");
    // The sent message is in the conversation.
    let (_, inbox) = api.get("/api/inbox").await;
    assert_eq!(inbox["conversations"][0]["peer"], PEER, "{inbox}");
}

#[tokio::test]
async fn the_page_the_control_fallback_and_mrr_edges() {
    let api = start(false, None).await;
    let page = api.http.get(format!("{}/", api.url)).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    assert!(page.text().await.unwrap().contains("<html"));
    // Anything else goes to the proxy's control API.
    let (code, _) = api.get("/no-such-route").await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    // The operator's test redemption is the checkout's: a bad body is
    // refused before any token is read.
    let (code, _) = api
        .post("/api/test-redeem", json!({ "pool_url": "nope" }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);

    // A filter change with no running key, and keys MRR turns down.
    for body in [
        json!({ "rental_ids": "1,2" }),
        json!({ "rental_ids": [1, "2"] }),
        json!({ "rental_ids": 5 }),
        json!({}),
        json!({ "key": "k", "secret": "s" }),
    ] {
        let (code, v) = api.post("/api/mrr", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body}: {v}");
    }
    let bad_json = api
        .req(reqwest::Method::POST, "/api/mrr")
        .header("content-type", "application/json")
        .body("{")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_json.status(), StatusCode::BAD_REQUEST);

    // Capacity: every input checked.
    for body in [
        json!({ "rentals": "lots" }),
        json!({ "rentals": [{ "ths": -1, "hours": 1 }] }),
        json!({ "limit": "yes" }),
        json!({ "live_horizon_hours": "soon" }),
        json!({ "live_horizon_hours": 0.01 }),
    ] {
        let (code, v) = api.post("/api/capacity", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body}: {v}");
    }
    let (code, v) = api
        .post(
            "/api/capacity",
            json!({ "rentals": [{ "ths": 2, "hours": 3, "label": "r" }], "limit": null, "live_horizon_hours": 24, "restock_live": true }),
        )
        .await;
    assert!(
        code == StatusCode::OK || code == StatusCode::BAD_REQUEST,
        "{code}: {v}"
    );
}

#[tokio::test]
async fn saved_settings_that_no_longer_make_sense_are_ignored() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("operator-settings.json");
    std::fs::write(
        &path,
        json!({
            "issuance_paused": true,
            "markup_bps": -5,
            "heat_j_per_th": -1.0,
            "fixed_msat_per_pih": -3.0,
            "price_source": "astrology",
            "rig_j_per_th": { "ok.rig": 18.0, "typo.rig": 0.0 },
            "rig_session_keep_days": 0,
            "terms": { "NOPE": "x" },
            "default_pool": { "url": "http://not-a-pool", "account": "a.b" },
        })
        .to_string(),
    )
    .unwrap();
    let api = start(false, Some(&path)).await;
    assert!(api.controls.issuance_paused());
    assert_eq!(api.controls.fixed_msat_per_pih(), None);
    // A saved efficiency out of range is dropped; the rest stays.
    assert_eq!(api.controls.rig_efficiency.get("ok.rig"), Some(18.0));
    assert_eq!(api.controls.rig_efficiency.get("typo.rig"), None);
    assert!(api.controls.default_pool().is_none());

    // Unreadable or unparsable settings are an error at startup.
    let controls = MintControls::with_capacity(0, Arc::new(CapacityBook::new()));
    std::fs::write(&path, "not json").unwrap();
    assert!(controls.persist_to(path.clone()).is_err());
    assert!(controls.persist_to(tmp.path().to_path_buf()).is_err());
}

/// Seller and terms values: the environment's until the operator saves
/// one; saved with the settings, cleared back with null.
#[tokio::test]
async fn terms_values_are_set_saved_and_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("operator-settings.json");
    let api = start(false, Some(&path)).await;
    api.controls
        .terms
        .configure(
            Some("By {{SELLER_NAME}}, {{CONTACT}}.".into()),
            Some("/terms/".into()),
            [
                ("SELLER_NAME", "Env Co".to_string()),
                ("CONTACT", "env@example.com".to_string()),
            ]
            .into_iter()
            .collect(),
        )
        .unwrap();

    let (code, v) = api.get("/api/terms").await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["served"], true);
    assert_eq!(v["fields"][0]["key"], "SELLER_NAME");
    assert_eq!(v["fields"][0]["source"], "env");
    assert_eq!(v["fields"][0]["env"], "HASHU_SELLER_NAME");

    for body in [
        json!({}),
        json!({ "set": [] }),
        json!({ "set": { "SELLER_NAME": 5 } }),
        json!({ "set": { "NOPE": "x" } }),
    ] {
        let (code, v) = api.post("/api/terms", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body} -> {v}");
    }
    let (code, _) = answer(
        api.req(reqwest::Method::POST, "/api/terms")
            .header("content-type", "application/json")
            .body("{"),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);

    let (code, v) = api
        .post(
            "/api/terms",
            json!({ "set": { "SELLER_NAME": "Saved Co" } }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["fields"][0]["value"], "Saved Co");
    assert_eq!(v["fields"][0]["source"], "saved");
    assert_eq!(api.controls.terms.seller().unwrap().name, "Saved Co");
    assert!(api.controls.terms.page().unwrap().contains("By Saved Co"));
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["terms"]["SELLER_NAME"], "Saved Co");

    // A restart loads it.
    let controls = MintControls::with_capacity(0, Arc::new(CapacityBook::new()));
    controls.persist_to(path.clone()).unwrap();
    assert_eq!(controls.terms.saved()["SELLER_NAME"], "Saved Co");

    // Null goes back to the environment's.
    let (code, v) = api
        .post("/api/terms", json!({ "set": { "SELLER_NAME": null } }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["fields"][0]["value"], "Env Co");
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved.get("terms"), None);
}

/// Rig sessions (with IP addresses) are kept 90 days unless the operator
/// sets another period; the period is checked and saved with the settings.
/// The only test that changes the period (it is process-wide).
#[tokio::test]
async fn rig_session_period_defaults_to_90_days_and_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("operator-settings.json");
    let api = start(false, Some(&path)).await;

    let (code, v) = api.get("/api/rig-sessions").await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(
        v,
        json!({ "keep_days": 90, "default_days": 90, "min_days": 1, "max_days": 3650 })
    );
    for body in [
        json!({}),
        json!({ "keep_days": 0 }),
        json!({ "keep_days": 3651 }),
        json!({ "keep_days": -1 }),
        json!({ "keep_days": 1.5 }),
        json!({ "keep_days": "30" }),
    ] {
        let (code, v) = api.post("/api/rig-sessions", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body} -> {v}");
    }
    let (code, _) = answer(
        api.req(reqwest::Method::POST, "/api/rig-sessions")
            .header("content-type", "application/json")
            .body("{"),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert_eq!(hashu_cli::telemetry::session_keep_days(), 90);

    let (code, v) = api
        .post("/api/rig-sessions", json!({ "keep_days": 30 }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["keep_days"], 30);
    assert_eq!(hashu_cli::telemetry::session_keep_days(), 30);
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["rig_session_keep_days"], 30);

    // A restart loads the saved period.
    hashu_cli::telemetry::set_session_keep_days(90).unwrap();
    let controls = MintControls::with_capacity(0, Arc::new(CapacityBook::new()));
    controls.persist_to(path.clone()).unwrap();
    assert_eq!(hashu_cli::telemetry::session_keep_days(), 30);
    hashu_cli::telemetry::set_session_keep_days(90).unwrap();
}

/// Miner deliveries: hashes per miner and redemption, as decimal strings.
#[tokio::test]
async fn miner_deliveries_list_each_miners_work() {
    let api = start(false, None).await;
    let (code, v) = api.get("/api/miner-deliveries").await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["miners"], json!([]));

    let id = hashu_core::redemption::RedemptionId::from_bytes([7; 16]);
    let d = &api.controls.miner_deliveries;
    d.record("alice", id, u128::MAX - 1);
    d.record("bob", id, 5);
    let (_, v) = api.get("/api/miner-deliveries").await;
    assert_eq!(v["miners"][0]["miner"], "alice");
    assert_eq!(v["miners"][0]["hashes"], (u128::MAX - 1).to_string());
    assert_eq!(v["miners"][1]["redemptions"][id.to_string()], "5");
}

/// A database of its own for one test, on the server `HASHU_TEST_OPS_DB`
/// names (CI runs one); `None` skips the test.
async fn fresh_ops_db(name: &str) -> Option<String> {
    let url = std::env::var("HASHU_TEST_OPS_DB").ok()?;
    let (client, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let db = format!("hashu_test_{name}");
    client
        .batch_execute(&format!("DROP DATABASE IF EXISTS {db}"))
        .await
        .unwrap();
    client
        .batch_execute(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    let (base, _) = url.rsplit_once('/').unwrap();
    Some(format!("{base}/{db}"))
}

/// While the ops database can't be reached a shared miner can't offer,
/// and the operator sees no offers.
#[tokio::test]
async fn shared_mine_offers_stop_while_the_database_is_down() {
    let api = start(false, None).await;
    // Nothing listens on port 1.
    let store = hashu_cli::shared_mine::OfferStore::new(
        "postgres://hashu:x@127.0.0.1:1/ops",
        api.controls.miner_deliveries.clone(),
    );
    let _ = api.controls.offers.set(Arc::new(store));
    let registry = hashu_proxy::suppliers::SupplierRegistry::from_secrets([("alice", "a-key")])
        .with_shared(["alice"]);
    let proxy = Arc::new(
        hashu_proxy::router::Router::new("pool:3333", api.ledger.clone())
            .with_suppliers(Arc::new(registry)),
    );
    let _ = api.checkout.router.set(proxy);
    let checkout_url = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let app = hashu_cli::checkout::router(api.checkout.clone());
        tokio::spawn(async move { axum::serve(l, app).await });
        url
    };
    let url = format!("{checkout_url}/v1/hashu/offers/alice");
    for body in [
        None,
        Some(json!({ "ask_sats_per_eih": 600 })),
        Some(json!({ "remove": true })),
    ] {
        let r = match &body {
            Some(b) => api
                .http
                .post(&url)
                .header("content-type", "application/json")
                .body(b.to_string()),
            None => api.http.get(&url),
        };
        let (code, _) = answer(r.header(hashu_cli::shared_mine::KEY_HEADER, "a-key")).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{body:?}");
    }
    // Saving averages fails quietly; it is tried again next minute.
    hashu_cli::shared_mine::observe_once(&api.checkout).await;
    let (_, v) = api.get("/api/offers").await;
    assert_eq!(v["on"], true);
    assert_eq!(v["offers"], json!([]));
    assert!(v["error"].is_string());
}

/// Shared mine offers: a shared miner sets and withdraws its offer with
/// its key; the operator sees every offer with its cap.
#[tokio::test]
async fn shared_mine_miners_set_offers_capped_by_hashrate() {
    let api = start(false, None).await;
    // No shared mine database yet.
    let (_, v) = api.get("/api/offers").await;
    assert_eq!(v["on"], false);
    let checkout_url = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let app = hashu_cli::checkout::router(api.checkout.clone());
        tokio::spawn(async move { axum::serve(l, app).await });
        url
    };
    let offer = |miner: &str, key: Option<&str>, body: Option<Value>| {
        let url = format!("{checkout_url}/v1/hashu/offers/{miner}");
        let mut r = match &body {
            Some(b) => api
                .http
                .post(url)
                .header("content-type", "application/json")
                .body(b.to_string()),
            None => api.http.get(url),
        };
        if let Some(k) = key {
            r = r.header(hashu_cli::shared_mine::KEY_HEADER, k);
        }
        answer(r)
    };
    let (code, _) = offer("alice", Some("a-key"), None).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);

    let Some(db) = fresh_ops_db("shared_offers").await else {
        return;
    };
    let book = Arc::new(hashu_cli::shared_mine::OfferStore::new(
        &db,
        api.controls.miner_deliveries.clone(),
    ));
    let _ = api.controls.offers.set(book.clone());
    let (code, _) = offer("alice", Some("a-key"), None).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "no proxy yet");

    let registry = hashu_proxy::suppliers::SupplierRegistry::from_secrets([
        ("alice", "a-key"),
        ("bob", "b-key"),
    ])
    .with_shared(["alice"]);
    let proxy = Arc::new(
        hashu_proxy::router::Router::new("pool:3333", api.ledger.clone())
            .with_suppliers(Arc::new(registry)),
    );
    let _ = api.checkout.router.set(proxy);

    // Wrong key, or a supplier outside the shared mine: refused.
    for (m, k) in [
        ("alice", Some("nope")),
        ("alice", None),
        ("bob", Some("b-key")),
    ] {
        let (code, _) = offer(m, k, None).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED, "{m}");
    }
    // Nothing offered and no rigs: folding in hashrate records nobody.
    hashu_cli::shared_mine::observe_once(&api.checkout).await;
    assert_eq!(book.average_ths("alice").await.unwrap(), 0.0);
    let (code, v) = offer("alice", Some("a-key"), None).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert!(v["offer"].is_null());
    assert_eq!(
        v["horizon_hours"],
        hashu_cli::shared_mine::DEFAULT_HORIZON_HOURS
    );

    for body in [
        json!({ "ask_sats_per_eih": 0 }),
        json!({ "ask_sats_per_eih": "cheap" }),
        json!({ "ask_sats_per_eih": 600, "max_tih": -1 }),
        json!({ "ask_sats_per_eih": 600, "max_tih": 0 }),
        json!("x"),
    ] {
        let (code, v) = offer("alice", Some("a-key"), Some(body.clone())).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body} -> {v}");
    }
    let (code, _) = answer(
        api.http
            .post(format!("{checkout_url}/v1/hashu/offers/alice"))
            .header(hashu_cli::shared_mine::KEY_HEADER, "a-key")
            .body("{"),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);

    let (code, v) = offer(
        "alice",
        Some("a-key"),
        Some(json!({ "ask_sats_per_eih": 600, "max_tih": null })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["offer"]["ask_sats_per_eih"], 600);
    // No hashrate measured yet: nothing to sell.
    assert_eq!(v["offer"]["available_tih"], 0);

    // With 1 TH/s on average she can sell a horizon of it.
    book.observe(&[("alice".into(), 1.0)], 24.0, 1)
        .await
        .unwrap();
    let (code, v) = offer(
        "alice",
        Some("a-key"),
        Some(json!({ "ask_sats_per_eih": 600, "max_tih": 5000 })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["offer"]["available_tih"], 5000);
    let (_, v) = api.get("/api/offers").await;
    assert_eq!(v["on"], true);
    assert_eq!(v["offers"][0]["miner"], "alice");
    assert_eq!(v["offers"][0]["average_ths"], 1.0);
    assert!(v["offers"][0]["cap_tih"].as_u64().unwrap() > 5000);
    assert_eq!(v["sales"], json!([]));

    // Lightning quotes fill from her offer before the mine's dearer stock.
    #[derive(Debug)]
    struct DearStock;
    impl hashu_mint::pricing::TihPricer for DearStock {
        fn price(&self, amount_tih: u64) -> Result<u64, hashu_mint::pricing::PricingError> {
            Ok(amount_tih)
        }
    }
    use hashu_mint::pricing::TihPricer;
    let lightning =
        hashu_cli::operator::ControlledPricer::new(Arc::new(DearStock), api.controls.clone())
            .selling_offers();
    let q = lightning.price_quote(1_000).unwrap();
    assert_eq!(q.fills.len(), 1);
    assert_eq!(
        (q.fills[0].miner.as_str(), q.fills[0].tih),
        ("alice", 1_000)
    );
    assert_eq!(q.fills[0].ask_sats_per_eih, 600);
    assert!(q.price < lightning.price(1_000).unwrap(), "{q:?}");
    // Past her 5,000 TiH the mine's stock fills the rest.
    let q = lightning.price_quote(6_000).unwrap();
    assert_eq!(q.fills[0].tih, 5_000);
    assert!(q.price > 1_000);
    // Other rails, and future epochs, sell the mine's stock only.
    let usdt =
        hashu_cli::operator::ControlledPricer::new(Arc::new(DearStock), api.controls.clone());
    assert!(usdt.price_quote(1_000).unwrap().fills.is_empty());
    // Paused: nothing sells.
    api.controls.set_issuance_paused(true);
    assert!(lightning.price_quote(1_000).is_err());
    api.controls.set_issuance_paused(false);

    let (code, v) = offer("alice", Some("a-key"), Some(json!({ "remove": true }))).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert!(v["offer"].is_null());
    assert!(book.views(24.0).await.unwrap().is_empty());
}

/// Rig efficiency: stated per worker, checked, cleared with null, saved
/// with the settings; with none stated the mine reports none.
#[tokio::test]
async fn rig_efficiency_is_stated_per_worker_and_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("operator-settings.json");
    let api = start(false, Some(&path)).await;

    let (code, v) = api.get("/api/rig-efficiency").await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["rigs"], json!([]));
    assert!(v["current"]["j_per_th"].is_null());
    assert_eq!(v["current"]["basis"], "operator_stated");

    let (code, v) = api
        .post(
            "/api/rig-efficiency",
            json!({ "set": { "hashu.bitaxe": 17.5, "hashu.s19": 29.5 } }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["rigs"].as_array().unwrap().len(), 2);
    assert_eq!(v["rigs"][0]["worker"], "hashu.bitaxe");
    assert_eq!(v["rigs"][0]["j_per_th"], 17.5);
    assert!(v["rigs"][0]["hashrate_hs"].is_null());
    assert_eq!(v["rigs"][0]["sessions"], 0);
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["rig_j_per_th"]["hashu.s19"], 29.5);

    // Bad input changes nothing.
    for body in [
        json!({ "set": { "hashu.bitaxe": 0 } }),
        json!({ "set": { "hashu.bitaxe": "fast" } }),
        json!({ "set": { "": 20 } }),
        json!({ "hashu.bitaxe": 20 }),
    ] {
        let (code, v) = api.post("/api/rig-efficiency", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body} -> {v}");
    }
    let (code, _) = answer(
        api.req(reqwest::Method::POST, "/api/rig-efficiency")
            .header("content-type", "application/json")
            .body("{"),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert_eq!(api.controls.rig_efficiency.get("hashu.bitaxe"), Some(17.5));

    // Rigs the proxy has seen get a row too, stated or not.
    let proxy = Arc::new(
        hashu_proxy::router::Router::new("pool:3333", api.ledger.clone())
            .with_efficiency(api.controls.rig_efficiency.clone()),
    );
    let _ = api.checkout.router.set(proxy.clone());
    let conn = proxy.assign_with(
        hashu_proxy::credit::ConnectionId::next(),
        Some(&json!(["hashu.new", "x"])),
    );
    proxy.observe_share(conn.conn, 1.0, None);
    let (_, v) = api.get("/api/rig-efficiency").await;
    let workers: Vec<_> = v["rigs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["worker"].as_str().unwrap().to_string(),
                r["j_per_th"].as_f64(),
            )
        })
        .collect();
    assert!(workers.contains(&("hashu.new".into(), None)), "{workers:?}");
    // Not measured long enough for a rate: still no mine efficiency.
    assert!(v["current"]["j_per_th"].is_null());

    // A rig stating its own (jth= / w=) gets a row showing it; the operator's
    // figure wins, and it isn't saved.
    proxy.assign_with(
        hashu_proxy::credit::ConnectionId::next(),
        Some(&json!(["hashu.s19", "x,jth=21.5"])),
    );
    let (_, v) = api.get("/api/rig-efficiency").await;
    let row = |w: &str| {
        v["rigs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["worker"] == w)
            .cloned()
    };
    assert_eq!(row("hashu.s19").unwrap()["rig_j_per_th"], 21.5);
    assert_eq!(row("hashu.s19").unwrap()["j_per_th"], 29.5);
    assert!(row("hashu.bitaxe").unwrap()["rig_j_per_th"].is_null());
    assert_eq!(api.controls.rig_efficiency.get("hashu.s19"), Some(29.5));
    proxy.assign_with(
        hashu_proxy::credit::ConnectionId::next(),
        Some(&json!(["hashu.rigonly", "w=18"])),
    );
    let (_, v) = api.get("/api/rig-efficiency").await;
    let row = |w: &str| {
        v["rigs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["worker"] == w)
            .cloned()
    };
    assert!(row("hashu.rigonly").unwrap()["j_per_th"].is_null());
    // Watts with no measured rate yet: no J/TH.
    assert_eq!(row("hashu.rigonly").unwrap()["rig_watts"], 18.0);
    assert!(row("hashu.rigonly").unwrap()["rig_j_per_th"].is_null());

    // Null stops stating one; a restart reads the rest back.
    let (code, v) = api
        .post(
            "/api/rig-efficiency",
            json!({ "set": { "hashu.s19": null } }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let s19 = v["rigs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["worker"] == "hashu.s19");
    assert!(s19.unwrap()["j_per_th"].is_null(), "{v}");
    let restarted = MintControls::new(0);
    restarted.persist_to(path.clone()).unwrap();
    assert_eq!(restarted.rig_efficiency.get("hashu.bitaxe"), Some(17.5));
    assert_eq!(restarted.rig_efficiency.get("hashu.s19"), None);
    assert!(restarted.rig_efficiency.reported().is_empty());
    // With the operator's figure cleared, the rig's own is used.
    assert_eq!(api.controls.rig_efficiency.get("hashu.s19"), Some(21.5));

    // Nothing stated: the key leaves the file.
    let (code, _) = api
        .post(
            "/api/rig-efficiency",
            json!({ "set": { "hashu.bitaxe": null } }),
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(saved.get("rig_j_per_th").is_none());
}

/// Keys MRR accepts replace the running ones; a filter change then keeps
/// the key and changes only the rentals followed.
#[tokio::test]
async fn mrr_keys_are_checked_then_kept_for_filter_changes() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let mrr = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rental"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true, "data": { "rentals": [] }
        })))
        .mount(&mrr)
        .await;
    let api = start_full(false, None, None, &mrr.uri(), false).await;
    let (code, v) = api
        .post(
            "/api/mrr",
            json!({ "key": "key-AAAA", "secret": "s", "rental_ids": "12" }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["connected"], true);
    assert_eq!(v["key_hint"], "…AAAA");
    assert_eq!(v["rental_ids"], json!(["12"]));

    let (code, v) = api
        .post("/api/mrr", json!({ "rental_ids": [12, "13"] }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["key_hint"], "…AAAA");
    assert_eq!(v["rental_ids"], json!(["12", "13"]));
    // No key and no filter: nothing to change.
    let (code, v) = api.post("/api/mrr", json!({ "rental_ids": null })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().contains("nothing to change"));
}

/// A NiceHash key is checked (balance read) before it is saved, shown
/// only as its last 4 characters, checked again on request and cleared.
#[tokio::test]
async fn nicehash_keys_are_checked_shown_masked_and_cleared() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let nh = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/time"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "serverTime": 1u64 })))
        .mount(&nh)
        .await;
    Mock::given(method("GET"))
        .and(path("/main/api/v2/accounting/account2/BTC"))
        .and(header("X-Organization-Id", "org-good"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "currency": "BTC", "available": "0.0012", "totalBalance": "0.0012"
        })))
        .mount(&nh)
        .await;
    Mock::given(method("GET"))
        .and(path("/main/api/v2/accounting/account2/BTC"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "errors": [{ "message": "Invalid organization" }]
        })))
        .mount(&nh)
        .await;
    let api = start_full(false, None, None, &nh.uri(), false).await;

    let (code, v) = api.get("/api/nicehash").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["connected"], false);
    // Missing parts, bad JSON, nothing to check, and keys NiceHash refuses.
    for body in [
        json!({ "key": "k", "secret": "s" }),
        json!({ "check": true }),
        json!({ "key": "k", "secret": "s", "org_id": "org-bad" }),
    ] {
        let (code, v) = api.post("/api/nicehash", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body}: {v}");
    }
    let (code, _) = answer(api.req(reqwest::Method::POST, "/api/nicehash").body("{")).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);

    let (code, v) = api
        .post(
            "/api/nicehash",
            json!({ "key": "key-AAAA", "secret": "top-secret", "org_id": "org-good" }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["connected"], true);
    assert_eq!(v["source"], "gui");
    assert_eq!(v["key_hint"], "…AAAA");
    assert_eq!(v["org_id"], "org-good");
    assert_eq!(v["last_check"]["balance"]["available"], 0.0012);
    assert!(!v.to_string().contains("top-secret"));
    // The dashboard carries the same status, still without the secret.
    let (_, op) = api.get("/api/operator").await;
    assert_eq!(op["nicehash"]["key_hint"], "…AAAA");
    assert!(!op.to_string().contains("top-secret"));

    let (code, v) = api.post("/api/nicehash", json!({ "check": true })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert!(v["last_check"]["error"].is_null());

    let (code, v) = api.post("/api/nicehash", json!({ "clear": true })).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["connected"], false);
    assert!(v["key_hint"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_hashes_dated_to_a_future_epoch() {
    let relay = hashu_mint::testing::FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let api = start_full(
        false,
        None,
        Some((tmp.path(), relay.url.as_str())),
        "http://127.0.0.1:9",
        true,
    )
    .await;
    let epochs = api.epochs.clone().unwrap();
    let send = |body: Value| api.post("/api/inbox/send-hashes", body);

    // Epochs that can't be sent: ended, beyond the horizon, not a number,
    // and more than the epoch can deliver.
    for (epoch, says, status) in [
        (json!(9), "has ended", StatusCode::BAD_REQUEST),
        (json!("11"), "whole number", StatusCode::BAD_REQUEST),
        (json!(40), "beyond the horizon", StatusCode::CONFLICT),
    ] {
        let (code, v) = send(json!({ "peer": PEER, "amount_tih": 8, "epoch": epoch })).await;
        assert_eq!(code, status, "{v}");
        assert!(v["error"].as_str().unwrap().contains(says), "{v}");
    }
    let free = epochs
        .plan()
        .unwrap()
        .iter()
        .find(|r| r.epoch == 11)
        .unwrap()
        .free_tih
        .floor() as u64;
    let (code, v) = send(json!({ "peer": PEER, "amount_tih": free + 1, "epoch": 11 })).await;
    if free < MAX_TEST_MINT_TIH {
        assert_eq!(code, StatusCode::CONFLICT, "{v}");
        assert!(v["error"].as_str().unwrap().contains("has room"), "{v}");
    }
    assert!(epochs.purchases().is_empty(), "nothing reserved");

    let (_, before) = api.get("/api/operator").await;
    let owed_before = before["obligations"]["total_tih_owed"].as_f64().unwrap();

    // The current epoch sells as before, with the live keyset.
    let (code, v) = send(json!({ "peer": PEER, "amount_tih": 4, "epoch": 10 })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert!(v["epoch"].is_null(), "{v}");
    let current: cdk::nuts::Token = v["token"].as_str().unwrap().parse().unwrap();
    let live = cdk::nuts::nut02::ShortKeysetId::from(epochs.keyset_for(10).unwrap().id);
    let ids = |t: &cdk::nuts::Token| -> Vec<cdk::nuts::nut02::ShortKeysetId> {
        match t {
            cdk::nuts::Token::TokenV4(t) => t.token.iter().map(|k| k.keyset_id.clone()).collect(),
            _ => panic!("expected a V4 token"),
        }
    };
    assert!(ids(&current).iter().all(|id| *id == live));

    // Epoch 11: signed with its keyset and owed there, not now.
    let (code, v) = send(json!({ "peer": PEER, "amount_tih": 1536, "epoch": 11 })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["epoch"], 11);
    assert_eq!(relay.events().len(), 2, "two gift wraps");
    let token: cdk::nuts::Token = v["token"].as_str().unwrap().parse().unwrap();
    let k11 = cdk::nuts::nut02::ShortKeysetId::from(epochs.keyset_for(11).unwrap().id);
    assert!(ids(&token).iter().all(|id| *id == k11), "{token}");
    let memo = token.memo().clone().unwrap();
    assert!(
        memo.contains("dated to epoch 11 (from block 22,176)"),
        "{memo}"
    );
    assert_eq!(epochs.dated().get(&11), Some(&1536));
    let row = epochs
        .plan()
        .unwrap()
        .into_iter()
        .find(|r| r.epoch == 11)
        .unwrap();
    assert!(row.owed_tih >= 1536.0, "{row:?}");
    let (_, after) = api.get("/api/operator").await;
    assert_eq!(
        after["obligations"]["total_tih_owed"].as_f64().unwrap(),
        owed_before + 4.0,
        "only the current epoch's hashes are owed now: {after}"
    );

    // A wallet can't take them yet; once epoch 11 starts it can.
    let wallet = || async {
        cdk::wallet::Wallet::new(
            &api.mint_url,
            CurrencyUnit::Custom("tih".into()),
            Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap()),
            std::array::from_fn(|_| rand::random()),
            None,
        )
        .unwrap()
    };
    let opts = cdk::wallet::ReceiveOptions::default();
    let encoded = token.to_string();
    assert!(wallet()
        .await
        .receive(&encoded, opts.clone())
        .await
        .is_err());
    epochs.set_clock(EpochClock::new(11 * 2016 + 5));
    epochs.sync(&api.mint, api.keys.as_ref()).await.unwrap();
    let got = wallet().await.receive(&encoded, opts).await.unwrap();
    assert_eq!(u64::from(got), 1536);
}

#[tokio::test]
async fn send_hashes_to_an_epoch_needs_epochs_on() {
    let relay = hashu_mint::testing::FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let api = start_with(false, None, Some((tmp.path(), relay.url.as_str()))).await;
    assert!(api.epochs.is_none());
    let (code, v) = api
        .post(
            "/api/inbox/send-hashes",
            json!({ "peer": PEER, "amount_tih": 8, "epoch": 11 }),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"].as_str().unwrap().contains("HASHU_EPOCHS"), "{v}");
    // Null is the current epoch.
    let (code, v) = api
        .post(
            "/api/inbox/send-hashes",
            json!({ "peer": PEER, "amount_tih": 8, "epoch": null }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
}

/// A plain Cashu mint in `sat` (fake Lightning) on a loopback port.
async fn sat_mint() -> String {
    cashu_mint(CurrencyUnit::Sat).await
}

/// A plain Cashu mint in `unit` (fake Lightning) on a loopback port.
async fn cashu_mint(unit: CurrencyUnit) -> String {
    let mut b = MintBuilder::new(Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()));
    b.configure_unit(
        unit.clone(),
        UnitConfig {
            amounts: denoms(),
            input_fee_ppk: 0,
        },
    )
    .unwrap();
    let node = Arc::new(FakeWallet::new(
        cdk::types::FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 0.0,
        },
        HashMap::new(),
        HashSet::new(),
        0,
        unit.clone(),
    ));
    b.add_payment_processor(
        unit.clone(),
        PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Bolt11),
        MintMeltLimits::new(1, 1_000_000),
        node,
    )
    .await
    .unwrap();
    let keys = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
    let mint = Arc::new(b.build_with_seed(keys, &[3u8; 32]).await.unwrap());
    mint.start().await.unwrap();
    let app = cdk_axum::create_mint_router(mint, vec!["bolt11".to_string()])
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// The operator picks the sat mints whose ecash the mine takes: each is
/// checked before it's added (it must answer and pay invoices in sats),
/// listed with what the mine holds there, removable, and saved.
#[tokio::test(flavor = "multi_thread")]
async fn trusted_sat_mints_are_checked_listed_and_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("operator-settings.json");
    let api = start(false, Some(&path)).await;
    let (code, v) = api.get("/api/sat-mints").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["mints"], json!([]));

    let sat = sat_mint().await;
    let (code, v) = api
        .post("/api/sat-mints", json!({ "add": format!("{sat}/") }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(
        v["mints"],
        json!([{ "url": sat, "trusted": true, "balance_sats": 0, "last_melt": null }])
    );
    // No batch melt threshold until the operator sets one.
    assert_eq!(v["melt_at_sats"], Value::Null);
    assert_eq!(api.controls.trusted_sat_mints(), vec![sat.clone()]);
    // Adding it again changes nothing.
    let (_, v) = api.post("/api/sat-mints", json!({ "add": sat })).await;
    assert_eq!(v["mints"].as_array().unwrap().len(), 1);
    // In the controls too, for the operator app.
    let (_, v) = api.get("/api/operator").await;
    assert_eq!(v["mint"]["controls"]["trusted_sat_mints"], json!([sat]));

    // Refused: not a URL, nothing answering, the mine itself, a mint that
    // melts only another unit, and no add or remove at all.
    let usd_only = cashu_mint(CurrencyUnit::Usd).await;
    for (body, needle) in [
        (json!({ "add": "mint.example" }), "https://"),
        (json!({ "add": "http://127.0.0.1:9" }), "didn't answer"),
        (json!({ "add": api.mint_url }), "this mine"),
        (
            json!({ "add": usd_only }),
            "doesn't pay Lightning invoices with sats",
        ),
        (json!({}), "add"),
        (json!({ "melt_at_sats": 0 }), "1 to"),
        (json!({ "melt_at_sats": 100_000_001u64 }), "1 to"),
        (json!({ "melt_at_sats": "ten" }), "whole number"),
        (json!({ "melt": "mint.example" }), "https://"),
    ] {
        let (code, v) = api.post("/api/sat-mints", body).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{needle}: {v}");
        assert!(
            v["error"].as_str().unwrap().contains(needle),
            "{needle}: {v}"
        );
    }

    // A batch melt threshold, then a melt by hand: nothing held there
    // yet, so it fails and says so on the mint's row.
    let (code, v) = api
        .post("/api/sat-mints", json!({ "melt_at_sats": 500 }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["melt_at_sats"], 500);
    assert_eq!(api.controls.sat_melt_at_sats(), Some(500));
    let (code, v) = api.post("/api/sat-mints", json!({ "melt": sat })).await;
    assert_eq!(code, StatusCode::BAD_GATEWAY, "{v}");
    let (_, v) = api.get("/api/sat-mints").await;
    assert!(
        v["mints"][0]["last_melt"]["error"]
            .as_str()
            .unwrap()
            .contains("no Lightning node"),
        "{v}"
    );

    // Saved, and a restart reads it back.
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["trusted_sat_mints"], json!([sat]));
    assert_eq!(saved["sat_melt_at_sats"], 500);
    let restarted = MintControls::new(0);
    restarted.persist_to(path.clone()).unwrap();
    assert!(restarted.trusts_sat_mint(&format!("{sat}/")));
    assert_eq!(restarted.sat_melt_at_sats(), Some(500));
    // Cleared: every payment melts at once again.
    let (_, v) = api
        .post("/api/sat-mints", json!({ "melt_at_sats": null }))
        .await;
    assert_eq!(v["melt_at_sats"], Value::Null);
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(saved.get("sat_melt_at_sats").is_none(), "{saved}");

    // Sats held there stay listed after the operator stops trusting it.
    api.wallets
        .keep(
            &sat,
            CurrencyUnit::Sat,
            proofs_in(&sat, CurrencyUnit::Sat, 7).await,
        )
        .await
        .unwrap();
    let (code, v) = api.post("/api/sat-mints", json!({ "remove": sat })).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["mints"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["mints"][0]["url"], sat);
    assert_eq!(v["mints"][0]["trusted"], false);
    assert_eq!(v["mints"][0]["balance_sats"], 7);
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["trusted_sat_mints"], json!([]));
}

/// An ehash pool stand-in: lists one flat day and one weighted day.
async fn ehash_pool(weighted: bool) -> wiremock::MockServer {
    use wiremock::matchers::{method, path};
    let s = wiremock::MockServer::start().await;
    let mut epochs = vec![json!({"unit": "hash_02ab_1", "number": 1, "share_scale": null})];
    if weighted {
        epochs.push(json!({"unit": "hash_02ab_2", "number": 7, "share_scale": 13}));
        // Closed and paid out: 1 sat over 97 ehash.
        epochs.push(json!({
            "unit": "hash_02ab_3", "number": 8, "share_scale": 13, "settled_at": 1,
            "pot_sats": 1, "issued_total": 97, "spent_total": 0, "paid_msat": 0,
        }));
    }
    wiremock::Mock::given(method("GET"))
        .and(path("/v1/ehash/epochs"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(json!({ "epochs": epochs })),
        )
        .mount(&s)
        .await;
    s
}

#[tokio::test(flavor = "multi_thread")]
async fn ehash_pools_are_checked_listed_and_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("operator-settings.json");
    let api = start(false, Some(&path)).await;
    let (code, v) = api.get("/api/ehash-mints").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["mints"], json!([]));
    assert_eq!(v["enabled"], true);

    let pool_server = ehash_pool(true).await;
    let pool = pool_server.uri();
    let (code, v) = api
        .post("/api/ehash-mints", json!({ "add": format!("{pool}/") }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["mints"][0]["url"], pool);
    assert_eq!(v["mints"][0]["accepting"], true);
    assert_eq!(v["mints"][0]["held"]["units"], json!({}));
    assert_eq!(api.controls.trusted_ehash_mints(), vec![pool.clone()]);
    let (_, v) = api.get("/api/operator").await;
    assert_eq!(v["mint"]["controls"]["trusted_ehash_mints"], json!([pool]));

    // Refused: not a URL, nothing answering, the mine itself, a pool with
    // only flat days, and no add or remove at all.
    let flat_server = ehash_pool(false).await;
    let flat = flat_server.uri();
    for (body, needle) in [
        (json!({ "add": "mint.example" }), "https://"),
        (json!({ "add": "http://127.0.0.1:9" }), "didn't answer"),
        (json!({ "add": api.mint_url }), "this mine"),
        (json!({ "add": flat }), "no epoch with a share scale"),
        (json!({}), "add"),
        (json!("x"), "add"),
    ] {
        let (code, v) = api.post("/api/ehash-mints", body).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{needle}: {v}");
        assert!(
            v["error"].as_str().unwrap().contains(needle),
            "{needle}: {v}"
        );
    }

    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["trusted_ehash_mints"], json!([pool]));
    let restarted = MintControls::new(0);
    restarted.persist_to(path.clone()).unwrap();
    assert_eq!(
        restarted.trusted_ehash_mint(&format!("{pool}/")),
        Some(pool.clone())
    );

    // Switched off: still listed, no longer swapped; saved that way.
    let (code, v) = api
        .post("/api/ehash-mints", json!({ "remove": pool }))
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["mints"][0]["url"], pool);
    assert_eq!(v["mints"][0]["accepting"], false);
    assert_eq!(api.controls.trusted_ehash_mint(&pool), None);
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["ehash_mints_off"], json!([pool]));
    let restarted = MintControls::new(0);
    restarted.persist_to(path.clone()).unwrap();
    assert_eq!(restarted.ehash_mints_off(), vec![pool.clone()]);
    assert!(!api.controls.remove_trusted_ehash_mint("nonsense"));
    // Switched back on.
    let (_, v) = api.post("/api/ehash-mints", json!({ "add": pool })).await;
    assert_eq!(v["mints"][0]["accepting"], true);
    assert!(api.controls.ehash_mints_off().is_empty());
    // Dropped from the list.
    api.post("/api/ehash-mints", json!({ "remove": pool }))
        .await;
    let (code, v) = api
        .post("/api/ehash-mints", json!({ "forget": pool }))
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["mints"], json!([]));
    assert!(!api.controls.forget_ehash_mint(&pool));
}

/// Proofs of `amount` that only look like ehash (the operator API only
/// lists and hands them out here).
fn fake_ehash(amount: u64) -> cdk::nuts::Proofs {
    let key = cdk::nuts::SecretKey::generate().public_key();
    let id = cdk::nuts::Id::from_bytes(&[0, 1, 2, 3, 4, 5, 6, 7]).unwrap();
    (0..64)
        .filter(|i| amount & (1 << i) != 0)
        .map(|i| {
            cdk::nuts::Proof::new(
                cdk::Amount::from(1u64 << i),
                id,
                cdk::secret::Secret::generate(),
                key,
            )
        })
        .collect()
}

/// `amount` msat minted at the msat mint `url`.
async fn msat_proofs(url: &str, amount: u64) -> cdk::nuts::Proofs {
    proofs_in(url, CurrencyUnit::Msat, amount).await
}

async fn proofs_in(url: &str, unit: CurrencyUnit, amount: u64) -> cdk::nuts::Proofs {
    let wallet = cdk::wallet::Wallet::new(
        url,
        unit,
        Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap()),
        std::array::from_fn(|_| rand::random()),
        None,
    )
    .unwrap();
    let quote = wallet
        .mint_quote(
            PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Bolt11),
            Some(cdk::Amount::from(amount)),
            None,
            None,
        )
        .await
        .unwrap();
    for _ in 0..300 {
        let _ = wallet.check_mint_quote_status(&quote.id).await;
        if let Ok(p) = wallet
            .mint(&quote.id, cdk::amount::SplitTarget::default(), None)
            .await
        {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("mint never issued");
}

/// The operator controls the ehash the mine holds: each day listed with
/// where it stands at the pool and what a paid day pays, withdrawn as a
/// token, converted (paid days only), and the msat it converted to spent
/// on a Lightning invoice.
#[tokio::test(flavor = "multi_thread")]
async fn operator_controls_held_ehash() {
    let api = start(false, None).await;
    let pool_server = ehash_pool(true).await;
    let pool = pool_server.uri();
    api.controls.add_trusted_ehash_mint(&pool).unwrap();
    api.ehash
        .hold(&pool, "hash_02ab_2", fake_ehash(64))
        .unwrap();
    api.ehash
        .hold(&pool, "hash_02ab_3", fake_ehash(32))
        .unwrap();

    // A pool the mine holds ehash from but no longer takes: listed, off.
    api.ehash
        .hold("https://gone.pool", "hash_x_1", fake_ehash(4))
        .unwrap();
    let (code, v) = api.get("/api/ehash-mints").await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["mints"][1]["url"], "https://gone.pool");
    assert_eq!(v["mints"][1]["accepting"], false);
    assert_eq!(v["mints"][1]["days"][0]["ehash"], 4);
    let m = &v["mints"][0];
    assert_eq!(m["accepting"], true);
    assert_eq!(m["msat"], 0);
    assert_eq!(
        m["days"],
        json!([
            {"unit": "hash_02ab_2", "ehash": 64, "number": 7, "stage": "mining",
             "share_scale": 13, "msat_due": null, "converting": false},
            // 32000/97 = 329.
            {"unit": "hash_02ab_3", "ehash": 32, "number": 8, "stage": "paid",
             "share_scale": 13, "msat_due": 329, "converting": false},
        ])
    );
    assert_eq!(v["actions"], json!([]));

    // Refused: the day isn't paid out; the pool has no msat keyset; no
    // such pool or day; a bad URL.
    for (body, needle) in [
        (
            json!({"convert": {"mint": pool, "unit": "hash_02ab_2"}}),
            "hasn't paid out",
        ),
        (
            json!({"convert": {"mint": pool, "unit": "hash_02ab_3"}}),
            "keysets",
        ),
        (
            json!({"withdraw": {"mint": pool, "unit": "hash_02ab_1"}}),
            "holds no",
        ),
        (
            json!({"withdraw": {"mint": "mint.example", "unit": "x"}}),
            "pool's URL",
        ),
        (
            json!({"pay": {"mint": pool, "invoice": " "}}),
            "Lightning invoice",
        ),
    ] {
        let (code, v) = api.post("/api/ehash-mints", body).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{needle}: {v}");
        assert!(
            v["error"].as_str().unwrap().contains(needle),
            "{needle}: {v}"
        );
    }

    // Withdrawn: the token comes back and is kept in the record.
    let (code, v) = api
        .post(
            "/api/ehash-mints",
            json!({"withdraw": {"mint": format!("{pool}/"), "unit": "hash_02ab_2"}}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["done"]["ehash"], 64);
    let token: cdk::nuts::Token = v["done"]["token"].as_str().unwrap().parse().unwrap();
    assert_eq!(u64::from(token.value().unwrap()), 64);
    assert_eq!(v["mints"][0]["days"].as_array().unwrap().len(), 1);
    assert_eq!(v["actions"][0]["kind"], "withdraw");
    assert_eq!(v["actions"][0]["token"], v["done"]["token"]);

    // Msat the mine holds at a pool pay a Lightning invoice.
    let msat_mint = cashu_mint(CurrencyUnit::Msat).await;
    api.wallets
        .keep(
            &msat_mint,
            CurrencyUnit::Msat,
            msat_proofs(&msat_mint, 5000).await,
        )
        .await
        .unwrap();
    let invoice_at = cashu_mint(CurrencyUnit::Msat).await;
    let invoice = |amount: u64| {
        let at = invoice_at.clone();
        async move {
            let w = cdk::wallet::Wallet::new(
                &at,
                CurrencyUnit::Msat,
                Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap()),
                std::array::from_fn(|_| rand::random()),
                None,
            )
            .unwrap();
            w.mint_quote(
                PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Bolt11),
                Some(cdk::Amount::from(amount)),
                None,
                None,
            )
            .await
            .unwrap()
            .request
        }
    };
    let (code, v) = api
        .post(
            "/api/ehash-mints",
            json!({"pay": {"mint": msat_mint, "invoice": invoice(9000).await}}),
        )
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"].as_str().unwrap().contains("holds 5000"), "{v}");
    let (code, v) = api
        .post(
            "/api/ehash-mints",
            json!({"pay": {"mint": msat_mint, "invoice": invoice(2000).await}}),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["done"]["msat"], 2000);
    let fee = v["done"]["fee_msat"].as_u64().unwrap();
    assert_eq!(
        api.wallets
            .balance_in(&msat_mint, CurrencyUnit::Msat)
            .await
            .unwrap(),
        3000 - fee
    );
}

/// The designated pool for expired epochs, set while the mine runs: it
/// needs epochs on, starts from the environment's, is checked, saved (and
/// wins from then on), turns off without unsealing anything, and keeps its
/// mint while a sealed epoch still needs it.
#[tokio::test(flavor = "multi_thread")]
async fn the_expired_epoch_pool_is_set_checked_and_saved() {
    use hashu_cli::operator::ExpiredPoolSetting;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("operator-settings.json");
    let api = start_full(false, Some(&path), None, "http://127.0.0.1:9", true).await;
    // The only test here that sets the pool up: before it, no epochs.
    let (code, v) = api.get("/api/expired-pool").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["available"], false);
    let (code, v) = api.post("/api/expired-pool", json!({ "on": true })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"].as_str().unwrap().contains("epochs on"), "{v}");
    // The ehash reserve needs epochs on too.
    let (code, v) = api.get("/api/reserve").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        (v["available"].as_bool(), v["on"].as_bool()),
        (Some(false), Some(false))
    );
    let (code, v) = api.post("/api/reserve", json!({ "on": true })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"].as_str().unwrap().contains("epochs on"), "{v}");
    let pots = Arc::new(hashu_mint::expired_pot::Pots::open(None).unwrap());
    hashu_cli::expired::init(&[7u8; 64], pots.clone());
    // No pool configured: nothing to start, nothing to turn off.
    hashu_cli::expired::start(None, true).unwrap();
    assert!(hashu_cli::expired::operator().is_none());
    let (code, v) = api.post("/api/expired-pool", json!({ "on": false })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["source"], Value::Null);
    let (code, v) = api
        .post("/api/expired-pool/release", json!({ "epoch": 9 }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"].as_str().unwrap().contains("nothing is sealed"));

    // The environment's pool shows until the operator saves one.
    let pool_server = ehash_pool(true).await;
    let pool = pool_server.uri();
    api.controls.set_expired_pool_env(Some(ExpiredPoolSetting {
        on: true,
        mint: pool.clone(),
        stratum: "stratum+tcp://pool.example:3333".into(),
        worker: "hashu".into(),
        backups: Vec::new(),
    }));
    let (_, v) = api.get("/api/expired-pool").await;
    assert_eq!(v["available"], true);
    assert_eq!(
        (v["source"].as_str(), v["on"].as_bool()),
        (Some("env"), Some(false))
    );
    assert_eq!(v["mint"], pool);
    assert_eq!(v["current_epoch"], 10);
    assert!(v["ends_at"].as_u64().unwrap() > 0);
    assert_eq!(v["default_worker"], "hashu");

    // Refused: bad input, and a mint that doesn't answer as an ehash pool.
    for body in [
        json!({ "on": "yes" }),
        json!({ "on": true, "stratum": "http://pool:1" }),
        json!({ "on": true, "mint": "ftp://x" }),
        json!({ "on": true, "mint": "http://127.0.0.1:9" }),
    ] {
        let (code, v) = api.post("/api/expired-pool", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body} -> {v}");
    }
    let (code, _) = answer(
        api.req(reqwest::Method::POST, "/api/expired-pool")
            .header("content-type", "application/json")
            .body("{"),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(hashu_cli::expired::operator().is_none());

    // On, with the env's URLs and the operator's worker.
    let (code, v) = api
        .post(
            "/api/expired-pool",
            json!({ "on": true, "worker": " rig.1 " }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(
        (v["source"].as_str(), v["on"].as_bool()),
        (Some("settings"), Some(true))
    );
    assert_eq!(v["worker"], "rig1");
    assert!(v["user"].as_str().unwrap().ends_with(".rig1"), "{v}");
    assert_eq!(v["running_mint"], pool);
    assert_eq!(v["backups"], json!([]));
    assert_eq!(v["max_backups"], 3);
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["expired_pool"]["on"], true);
    assert_eq!(saved["expired_pool"]["mint"], pool);
    let p = hashu_cli::expired::operator().unwrap();
    assert!(p.sealing());
    // The pass would set the first sealed epoch; say it did.
    assert_eq!(pots.since_epoch(10), 10);

    // Off: the pool goes (nothing is sealed), the setting stays.
    let (code, v) = api.post("/api/expired-pool", json!({ "on": false })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["on"], false);
    assert_eq!(v["mint"], pool);
    assert!(hashu_cli::expired::operator().is_none());
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["expired_pool"]["on"], false);

    // The reserve is mined at the expired-epoch pool: refused while off.
    let (code, v) = api.post("/api/reserve", json!({ "on": true })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("pool for expired epochs"),
        "{v}"
    );

    // Back on: sealing starts again from the epoch running then.
    let (code, v) = api.post("/api/expired-pool", json!({ "on": true })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["since_epoch"], Value::Null);
    assert_eq!(v["worker"], "rig1");

    // The ehash reserve: on and saved, coverage counted from the plan.
    for body in [
        json!({ "on": "yes" }),
        json!({}),
        json!({ "public": 1 }),
        json!({ "on": true, "public": "no" }),
    ] {
        let (code, v) = api.post("/api/reserve", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body} -> {v}");
    }
    let (code, _) = answer(
        api.req(reqwest::Method::POST, "/api/reserve")
            .header("content-type", "application/json")
            .body("{"),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, v) = api.post("/api/reserve", json!({ "on": true })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(
        (v["on"].as_bool(), v["pool_on"].as_bool()),
        (Some(true), Some(true))
    );
    assert_eq!(v["ready"], true, "{v}");
    assert_eq!(v["pools"][0], pool);
    assert_eq!(v["holdings"], json!([]));
    assert!(v["planned_supply_tih"].as_f64().is_some());
    assert_eq!(v["rule"], "owed_tih <= planned_supply_tih + reserve_tih");
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["ehash_reserve"], true);
    assert!(api.controls.ehash_reserve());
    let (code, v) = api.post("/api/reserve", json!({ "on": false })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(
        (v["on"].as_bool(), v["selling_held"].as_bool()),
        (Some(false), Some(false))
    );
    assert_eq!(hashu_cli::reserve::wanted_tih(), None);
    let (code, _) = api.post("/api/reserve", json!({ "on": true })).await;
    assert_eq!(code, StatusCode::OK);
    // Published only when the operator says so; saved, and alone it
    // leaves the reserve as it was.
    assert_eq!(v["public"], false);
    let (code, v) = api.post("/api/reserve", json!({ "public": true })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(
        (v["public"].as_bool(), v["on"].as_bool()),
        (Some(true), Some(true))
    );
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["reserve_public"], true);
    let (code, v) = api.post("/api/reserve", json!({ "public": false })).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["public"], false);
    assert!(!api.controls.reserve_public());

    // Backups: each checked, listed in order, kept when left out.
    pots.open_epoch("ks9", 9, 0); // owing nothing: other tests share the pots
    let other_server = ehash_pool(true).await;
    for body in [
        json!({ "on": true, "backups": "x" }),
        json!({ "on": true, "backups": [{ "mint": other_server.uri() }] }),
        json!({ "on": true, "backups": [{ "mint": pool, "stratum": "stratum+tcp://b.example:1" }] }),
        json!({ "on": true, "backups": [{ "mint": "http://127.0.0.1:9", "stratum": "stratum+tcp://b.example:1" }] }),
    ] {
        let (code, v) = api.post("/api/expired-pool", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body} -> {v}");
    }
    let (code, v) = api
        .post(
            "/api/expired-pool",
            json!({ "on": true, "backups": [{ "mint": other_server.uri(), "stratum": "stratum+tcp://b.example:1" }] }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["backups"][0]["mint"], other_server.uri());
    let p = hashu_cli::expired::operator().unwrap();
    assert_eq!(p.pools().len(), 2);
    // Any pool can change, even with an epoch sealed: its ehash stays
    // where it was paid.
    let (code, v) = api
        .post(
            "/api/expired-pool",
            json!({ "on": true, "mint": other_server.uri(), "backups": [] }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["running_mint"], other_server.uri());
    let (code, v) = api
        .post("/api/expired-pool", json!({ "on": true, "mint": pool }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["backups"], json!([]));
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(saved["expired_pool"].get("backups").is_none());
    assert_eq!(v["sealed"]["ks9"]["owed_tih"], 0);
    // ...but the stratum and worker can change: same key, same pots.
    let before = hashu_cli::expired::operator().unwrap();
    let (code, v) = api
        .post(
            "/api/expired-pool",
            json!({ "on": true, "stratum": "stratum+ssl://pool.example:4333", "worker": "" }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["worker"], "hashu");
    let after = hashu_cli::expired::operator().unwrap();
    assert!(!Arc::ptr_eq(&before, &after));
    assert_eq!(after.config.stratum_url, "stratum+ssl://pool.example:4333");
    // Unchanged: the same pool stays.
    let (code, _) = api.post("/api/expired-pool", json!({ "on": true })).await;
    assert_eq!(code, StatusCode::OK);
    assert!(Arc::ptr_eq(
        &after,
        &hashu_cli::expired::operator().unwrap()
    ));

    // Off with a sealed epoch owed: kept for it, sealing nothing new.
    let (code, v) = api.post("/api/expired-pool", json!({ "on": false })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["on"], false);
    let kept = hashu_cli::expired::operator().expect("kept for the sealed epoch");
    assert!(!kept.sealing());
    assert_eq!(v["sealed"]["ks9"]["epoch"], 9);
    assert_eq!(v["stalled"], Value::Null);

    // Release: claims open early on the ehash epoch 9 holds; nothing
    // converts 1:1. With no ehash yet there is nothing to release.
    for (body, why) in [
        (json!({ "epoch": "nine" }), "expected"),
        (json!({ "epoch": 99 }), "isn't sealed"),
        (json!({ "epoch": 9 }), "no ehash"),
    ] {
        let (code, v) = api.post("/api/expired-pool/release", body).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
        assert!(v["error"].as_str().unwrap().contains(why), "{v}");
    }
    let (code, _) = answer(
        api.req(reqwest::Method::POST, "/api/expired-pool/release")
            .header("content-type", "application/json")
            .body("{"),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let ehash: cdk::nuts::Proofs = serde_json::from_value(json!([{
        "amount": 1,
        "id": "009a1f293253e41e",
        "secret": "operator-api-release",
        "C": "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
    }]))
    .unwrap();
    pots.deposit("ks9", "hash_release_test", ehash).unwrap();
    pots.note_rates(&[("hash_release_test".to_string(), 32)].into());
    let (code, v) = api
        .post("/api/expired-pool/release", json!({ "epoch": 9 }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["sealed"]["ks9"]["released"], true);
    assert_eq!(v["sealed"]["ks9"]["mining_more"], false, "owes nothing");

    // A restart reads the saved choice over the environment's, and keeps
    // the pool for the sealed epoch while off.
    let again = MintControls::new(0);
    again.set_expired_pool_env(Some(ExpiredPoolSetting {
        on: true,
        mint: "https://env.example".into(),
        stratum: "stratum+tcp://env.example:3333".into(),
        worker: String::new(),
        backups: Vec::new(),
    }));
    again.persist_to(path.clone()).unwrap();
    assert!(again.ehash_reserve());
    let (code, _) = api.post("/api/reserve", json!({ "on": false })).await;
    assert_eq!(code, StatusCode::OK);
    let (set, source) = again.expired_pool().unwrap();
    assert_eq!(
        (set.on, set.mint.as_str(), source),
        (false, pool.as_str(), "settings")
    );
    let cfg = hashu_cli::expired::check(&set.mint, &set.stratum, &set.worker).unwrap();
    hashu_cli::expired::start(Some(cfg.clone()), set.on).unwrap();
    assert!(!hashu_cli::expired::operator().unwrap().sealing());
    hashu_cli::expired::start(Some(cfg), true).unwrap();
    assert!(hashu_cli::expired::operator().unwrap().sealing());
}

/// A pool that answers subscribe, and authorize for any user but
/// `nobody`, on as many connections as asked.
async fn fake_pool() -> String {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((sock, _)) = l.accept().await {
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let v: Value = serde_json::from_str(&line).unwrap_or_default();
                    let out = match v["method"].as_str() {
                        Some("mining.subscribe") => {
                            json!({"id": v["id"], "result": [[["mining.notify", "s"]], "abcdef01", 4], "error": null})
                        }
                        Some("mining.authorize") if v["params"][0] == "nobody" => {
                            json!({"id": v["id"], "result": null, "error": [24, "unknown user", null]})
                        }
                        Some("mining.authorize") => {
                            json!({"id": v["id"], "result": true, "error": null})
                        }
                        _ => continue,
                    };
                    if w.write_all(format!("{out}\n").as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    format!("stratum+tcp://{addr}")
}

/// The operator switches the default pool and its account at runtime;
/// the rigs are never touched, the choice is saved, and reset goes back
/// to the environment's.
#[tokio::test]
async fn default_pool_and_account_are_switched_saved_and_reset() {
    use hashu_cli::operator::DefaultPoolSetting;
    use hashu_proxy::router::{DefaultPool, Router};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("operator-settings.json");
    let proxy = Arc::new(Router::new("old:3333", Arc::new(RedemptionLedger::new())));
    let api = start_core(
        false,
        Some(&path),
        None,
        "http://127.0.0.1:9",
        false,
        Some(proxy.clone()),
    )
    .await;
    api.controls.set_default_pool_env(Some(DefaultPoolSetting {
        url: "stratum+tcp://old:3333".into(),
        account: None,
    }));
    let (code, v) = api.get("/api/default-pool").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["source"], "env");
    assert_eq!(v["url"], "stratum+tcp://old:3333");
    assert_eq!(v["account"], Value::Null);
    assert_eq!(v["encrypted"], false);
    assert_eq!(v["available"], true);

    let pool = fake_pool().await;
    let (code, v) = api
        .post(
            "/api/default-pool",
            json!({ "url": pool, "account": " hashu " }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["source"], "settings");
    assert_eq!(v["account"], "hashu");
    let up = pool.trim_start_matches("stratum+tcp://").to_string();
    assert_eq!(
        proxy.default_pool(),
        DefaultPool {
            upstream: up.clone(),
            account: Some("hashu".into())
        }
    );
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        saved["default_pool"],
        json!({ "url": pool, "account": "hashu" })
    );
    // The public status shows the new pool.
    let (_, st) = api.get("/status").await;
    assert_eq!(st["default_upstream"], up.as_str());

    // Only the account changes when the url is left out.
    let (code, v) = api
        .post("/api/default-pool", json!({ "account": null }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["url"], pool.as_str());
    assert_eq!(proxy.default_pool().account, None);

    // Refused, and nothing changes: a bad account, one the pool refuses,
    // a pool that doesn't answer, not a pool URL, a wrong type.
    for body in [
        json!({ "account": "a.b" }),
        json!({ "account": "nobody" }),
        json!({ "url": "stratum+tcp://127.0.0.1:9", "account": "hashu" }),
        json!({ "url": "http://pool.example" }),
        json!({ "url": 5 }),
        json!({ "account": 5 }),
    ] {
        let (code, v) = api.post("/api/default-pool", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body}: {v}");
    }
    let (code, _) = answer(
        api.req(reqwest::Method::POST, "/api/default-pool")
            .header("content-type", "application/json")
            .body("nope"),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert_eq!(proxy.default_pool().upstream, up);

    // Saved over the environment's at the next start.
    let again = MintControls::with_capacity(0, Arc::new(CapacityBook::new()));
    again.persist_to(path.clone()).unwrap();
    let (p, src) = again.default_pool().unwrap();
    assert_eq!((p.url.as_str(), src), (pool.as_str(), "settings"));

    // Reset goes back to the environment's (not asked again).
    let (code, v) = api
        .post("/api/default-pool", json!({ "reset": true }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["source"], "env");
    assert_eq!(proxy.default_upstream(), "old:3333");
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(saved.get("default_pool").is_none(), "{saved}");
}

/// Without a proxy, or with no environment pool to reset to, it says so.
#[tokio::test]
async fn default_pool_needs_a_proxy() {
    let api = start(false, None).await;
    let (_, v) = api.get("/api/default-pool").await;
    assert_eq!(v["available"], false);
    let (code, _) = api
        .post("/api/default-pool", json!({ "url": "stratum+tcp://p:1" }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let proxy = Arc::new(hashu_proxy::router::Router::new(
        "old:3333",
        Arc::new(RedemptionLedger::new()),
    ));
    let api = start_core(false, None, None, "http://127.0.0.1:9", false, Some(proxy)).await;
    let (code, _) = api
        .post("/api/default-pool", json!({ "reset": true }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, _) = api.post("/api/default-pool", json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
}

/// The operator sets the rig secret from the app: generated or typed,
/// saved only as its SHA-256, applied at once, and the secret is shown in
/// that one answer. Clear goes back to the environment's.
#[tokio::test]
async fn rig_secret_is_generated_typed_saved_and_cleared() {
    use hashu_proxy::home::HomeConfig;
    use hashu_proxy::router::Router;
    use hashu_proxy::suppliers::secret_hash;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("operator-settings.json");
    let env_hash = secret_hash("from-env-secret");
    let proxy = Arc::new(
        Router::new("old:3333", Arc::new(RedemptionLedger::new())).with_home_pools(HomeConfig {
            operator_worker: Some("asherp".into()),
            operator_secret_sha256: Some(env_hash.clone()),
            ..HomeConfig::off()
        }),
    );
    let api = start_core(
        false,
        Some(&path),
        None,
        "http://127.0.0.1:9",
        false,
        Some(proxy.clone()),
    )
    .await;
    api.controls.set_rig_secret_env(Some(env_hash.clone()));
    let (code, v) = api.get("/api/rig-secret").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        v,
        json!({ "set": true, "source": "env", "env": true, "previous_secret_rigs": 0, "available": true })
    );

    // Generated: returned once, saved as its hash only.
    let (code, v) = api
        .post("/api/rig-secret", json!({ "generate": true }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["source"], "settings");
    let secret = v["secret"].as_str().unwrap().to_string();
    assert_eq!(secret.len(), 32);
    let hash = secret_hash(&secret);
    assert_eq!(
        proxy.home_config().operator_secret_sha256,
        Some(hash.clone())
    );
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains(&secret), "the secret itself is never saved");
    let saved: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(saved["rig_secret_sha256"], hash.as_str());
    // Never shown again.
    let (_, v) = api.get("/api/rig-secret").await;
    assert!(v.get("secret").is_none());
    assert!(!v.to_string().contains(&hash));
    // The previous secret (the env one) is kept for rigs still on it.
    assert_eq!(
        proxy.home_config().operator_secret_previous_sha256,
        None,
        "no rig is on it, so it is dropped at once"
    );

    // Typed, dropping the previous one at once.
    let (code, v) = api
        .post(
            "/api/rig-secret",
            json!({ "secret": " my-own-secret-1 ", "drop_previous": true }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["secret"], "my-own-secret-1");
    assert_eq!(
        proxy.home_config().operator_secret_sha256,
        Some(secret_hash("my-own-secret-1"))
    );
    // Saved over the environment's at the next start.
    let again = MintControls::with_capacity(0, Arc::new(CapacityBook::new()));
    again.persist_to(path.clone()).unwrap();
    let (h, src) = again.rig_secret().unwrap();
    assert_eq!(
        (h.as_str(), src),
        (secret_hash("my-own-secret-1").as_str(), "settings")
    );

    // Refused, and nothing changes.
    for body in [
        json!({ "secret": "short" }),
        json!({ "secret": "has,comma-in-it" }),
        json!({ "secret": "has space in it" }),
        json!({ "secret": "x".repeat(129) }),
        json!({ "secret": 5 }),
        json!({}),
    ] {
        let (code, v) = api.post("/api/rig-secret", body.clone()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body}: {v}");
    }
    assert_eq!(
        proxy.home_config().operator_secret_sha256,
        Some(secret_hash("my-own-secret-1"))
    );

    // Clear: back to the environment's.
    let (code, v) = api.post("/api/rig-secret", json!({ "clear": true })).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["source"], "env");
    assert!(v.get("secret").is_none());
    assert_eq!(proxy.home_config().operator_secret_sha256, Some(env_hash));
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(saved.get("rig_secret_sha256").is_none(), "{saved}");
    // The operator app learns where the secret comes from.
    let (_, st) = api.get("/api/operator").await;
    assert_eq!(st["proxy"]["workers"]["secret_source"], "env", "{st}");
}

/// Without a proxy there is nothing to set; a bad saved hash is ignored.
#[tokio::test]
async fn rig_secret_needs_a_proxy() {
    let api = start(false, None).await;
    let (_, v) = api.get("/api/rig-secret").await;
    assert_eq!(v["available"], false);
    assert_eq!(v["set"], false);
    let (code, _) = api
        .post("/api/rig-secret", json!({ "generate": true }))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("operator-settings.json");
    std::fs::write(&path, r#"{"rig_secret_sha256":"nothex"}"#).unwrap();
    let c = MintControls::with_capacity(0, Arc::new(CapacityBook::new()));
    c.persist_to(path).unwrap();
    assert_eq!(c.rig_secret(), None);
    assert_eq!(hashu_cli::operator::check_secret_hash(" AB"), None);
    assert_eq!(
        hashu_cli::operator::check_secret_hash(&"AB".repeat(32)),
        Some("ab".repeat(32))
    );
}

/// A new secret keeps rigs on the old one until they reconnect; a leaked
/// one can be dropped at once, and its rigs move off.
#[tokio::test]
async fn old_rig_secret_is_kept_until_dropped() {
    use hashu_proxy::credit::ConnectionId;
    use hashu_proxy::home::HomeConfig;
    use hashu_proxy::router::Router;
    use hashu_proxy::suppliers::secret_hash;
    let proxy = Arc::new(
        Router::new("old:3333", Arc::new(RedemptionLedger::new())).with_home_pools(HomeConfig {
            operator_secret_sha256: Some(secret_hash("leaked-secret")),
            ..HomeConfig::off()
        }),
    );
    let api = start_core(
        false,
        None,
        None,
        "http://127.0.0.1:9",
        false,
        Some(proxy.clone()),
    )
    .await;
    api.controls
        .set_rig_secret_env(Some(secret_hash("leaked-secret")));
    proxy.assign_with(
        ConnectionId::next(),
        Some(&json!(["a.bitaxe", "pw=leaked-secret"])),
    );
    let (_, v) = api
        .post("/api/rig-secret", json!({ "generate": true }))
        .await;
    assert_eq!(v["previous_secret_rigs"], 1, "{v}");
    assert!(proxy
        .home_config()
        .operator_secret_previous_sha256
        .is_some());
    let (code, v) = api
        .post("/api/rig-secret", json!({ "drop_previous": true }))
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["previous_secret_rigs"], 0);
    assert_eq!(v["source"], "settings", "the new secret stays");
    assert!(v.get("secret").is_none());
    assert_eq!(proxy.home_config().operator_secret_previous_sha256, None);
}

/// Backups: `/api/operator` shows the backup job's last run, and
/// "Back up now" asks it for one. Without an ops database: none.
#[tokio::test]
async fn backup_now_asks_the_backup_job() {
    let api = start(false, None).await;
    let (_, v) = api.get("/api/operator").await;
    assert_eq!(v["backups"], Value::Null);
    let (code, _) = api.post("/api/backup-now", json!({})).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);

    // Unreachable: says so, and the button can't ask.
    let down = start(false, None).await;
    let _ = down
        .controls
        .backups
        .set(Arc::new(hashu_cli::backups::BackupLog::new(
            "postgres://hashu:x@127.0.0.1:1/ops",
        )));
    let (_, v) = down.get("/api/operator").await;
    assert_eq!(v["backups"]["error"], "ops database unreachable");
    let (code, _) = down.post("/api/backup-now", json!({})).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);

    let Some(url) = fresh_ops_db("backup_now").await else {
        return;
    };
    let _ = api
        .controls
        .backups
        .set(Arc::new(hashu_cli::backups::BackupLog::new(&url)));
    let (_, v) = api.get("/api/operator").await;
    assert_eq!(v["backups"]["last"], Value::Null);
    assert_eq!(v["backups"]["request"], Value::Null);
    let (code, v) = api.post("/api/backup-now", json!({})).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["request"]["state"], "waiting");
    let (_, v) = api.get("/api/operator").await;
    assert_eq!(v["backups"]["request"]["state"], "waiting");
}

/// Sales list each paid TiH quote with the sats it took in, leave test
/// mints out, and set the day's take against the rentals' daily cost.
#[tokio::test(flavor = "multi_thread")]
async fn sales_list_paid_quotes_and_the_rentals_cost() {
    let api = start(false, None).await;
    let (code, v) = api.get("/api/sales").await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["count"], 0, "{v}");
    assert!(v["first_s"].is_null(), "{v}");
    assert!(v["rentals"]["sats_per_day"].is_null(), "{v}");

    // A buyer pays 10 sats per TiH over Lightning; a test mint isn't sold.
    proofs_in(&api.mint_url, tih_unit(), 4).await;
    let (code, _) = api.post("/api/test-mint", json!({ "amount_tih": 5 })).await;
    assert_eq!(code, StatusCode::OK);
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    api.controls.capacity.set_mrr(
        Ok(vec![hashu_mint::capacity::Rental {
            id: "1".into(),
            label: String::new(),
            ths: 2.0,
            end_ms: (now_s + 3600) * 1000,
            sats_per_th: Some(0.5),
        }]),
        now_s * 1000,
    );

    let (_, v) = api.get("/api/sales").await;
    assert_eq!(v["count"], 1, "{v}");
    let sale = &v["sales"][0];
    assert_eq!(sale["rail"], "bolt11", "{v}");
    assert_eq!(sale["tih"], 4, "{v}");
    assert_eq!(sale["msat"], 40_000, "{v}");
    assert!(sale["time_s"].as_u64().unwrap() + 60 >= now_s, "{v}");
    assert_eq!(v["day"]["msat"], 40_000, "{v}");
    assert_eq!(v["all"]["tih"], 4, "{v}");
    assert_eq!(v["first_s"], sale["time_s"], "{v}");
    assert_eq!(v["rentals"]["sats_per_day"], 0.5 * 2.0 * 86_400.0, "{v}");
}

/// Automatic renting asks before each rental by default, takes its
/// settings with checks, and is behind the operator login.
#[tokio::test]
async fn rental_settings_and_confirm() {
    let mut api = start(true, None).await;
    assert_eq!(api.get("/api/autorent").await.0, StatusCode::UNAUTHORIZED);
    sign_in(&mut api).await;
    let (code, v) = api.get("/api/autorent").await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["settings"]["auto"], false);
    assert_eq!(v["settings"]["max_sats_per_day"], 15_000);
    assert_eq!(v["settings"]["max_sats_per_rental"], 3_000);
    assert_eq!(v["pool"]["url"], "stratum+tcp://mine.example:3335");
    let (code, v) = api.post("/api/autorent", json!({ "lanes": 11 })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
    let (code, _) = answer(api.req(reqwest::Method::POST, "/api/autorent").body("{")).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    // Auto purchase needs the pool first.
    let (code, _) = api.post("/api/autorent", json!({ "auto": true })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, v) = api
        .post(
            "/api/autorent",
            json!({ "lanes": 4,
                    "pool": { "url": "stratum+tcp://mine.example:3335", "user": "hashu", "pass": "pw" } }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!(v["base_ths"], 0.0, "no listing read yet");
    assert_eq!(v["settings"]["lanes"], 4);
    assert_eq!(v["pool"]["pass_set"], true);
    // Renting a proposal that isn't there is refused.
    let (code, _) = api
        .post("/api/autorent", json!({ "rent": "mrr-nope" }))
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    let (code, _) = api.post("/api/autorent", json!({ "rent": 5 })).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
}
