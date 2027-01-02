//! Buyer checkout page, served by `hashu mint run` on the mint's public
//! HTTP port at `/checkout/` (issue #3).
//!
//! A buyer picks an amount of TiH and a rail, pays the Lightning invoice
//! (or the USDT/USDC deposit) shown as a QR code, and gets a Cashu token for the
//! TiH. They can then paste the token back with their pool and worker to
//! redeem it as hashrate, and watch the hashrate land on their pool.
//!
//! The daemon runs a throwaway cdk wallet per checkout against its own mint
//! API, so the page needs no browser wallet. That makes the daemon briefly
//! hold the buyer's ecash: the token it hands over is bearer money, and so
//! is the one a redeemer pastes in. Any Cashu wallet that speaks the `tih`
//! unit can buy and redeem without this page.
//!
//! - `GET  /checkout/`: the page.
//! - `GET  /checkout/api/info`: price, rails, limits, whether issuance is on.
//! - `GET  /v1/hashu/hashprice`: what the mine sells hashes for, per epoch
//!   it sells (the current one and each future one its horizon reaches).
//! - `POST /checkout/api/buy` `{ amount_tih, method }`: a quote to pay.
//! - `GET  /checkout/api/buy/{id}`: quote state; once paid, the token.
//! - `POST /checkout/api/redeem` `{ token, pool_url, worker_name, outputs?,
//!   stop_hash? }`.
//! - `GET  /checkout/api/redemption/{id}`: progress and delivered work.
//! - `GET  /checkout/api/redemption/{id}/shares?from=n&limit=m`: the shares
//!   mined for it so far (block headers, from the share audit tree) and the
//!   tree's root, so the redeeming wallet can keep and check its own copy.
//! - `GET  /checkout/api/redemption/{id}/shares/rejected?from=n&limit=m`:
//!   shares the pool refused for it, with the pool's reason (never
//!   credited).
//! - `GET  /checkout/api/redemption/{id}/shares/ws?from=n&rejected_from=m`:
//!   both pushed over a WebSocket as they happen ([`crate::share_stream`]).
//! - `POST /api/redeem` `{ pool_url, worker_name, amount_tih? }`: the same
//!   redemption paid over HTTP 402 (Cashu NUT-24): no `X-Cashu` header
//!   gets a `402` with a payment request, a `cashuB` TiH token in
//!   `X-Cashu` opens the redemption. See [`crate::paid`].
//! - `GET  /checkout/order/{order_id}`: the page for one redemption order,
//!   a private link: delivery graph, then the change once it settles.
//! - `GET  /checkout/api/order/{order_id}`: that order's progress and, once
//!   the redemption has ended, where its change stands (see [`crate::orders`]).
//! - `POST /checkout/api/order/{order_id}/stop` `{ stop_secret }`: the
//!   redeemer stops the redemption early and gets the rest back as change.
//!   Refused (409) before `floor_tih` is delivered (only the operator can
//!   stop it then) and while a stop would return nothing.
//!   Redeem requests carry `stop_hash` (SHA-256 of the secret) for this;
//!   the page derives the secret from the key in the order link's `#`.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{from_fn, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Json;
use cdk::amount::SplitTarget;
use cdk::mint_url::MintUrl;
use cdk::nuts::nut00::KnownMethod;
use cdk::nuts::{CurrencyUnit, MintQuoteState, PaymentMethod, State as ProofSpentState, Token};
use cdk::wallet::Wallet;
use cdk::Amount;
use hashu_core::availability::RigsDown;
use hashu_core::redemption::{Pauser, RedemptionId, RedemptionLedger, HASHES_PER_TIH};
use hashu_mint::capacity::{LiveView, MIN_PURCHASE_TIH};
use hashu_mint::melt::{redemption_id_for, METHOD as HASHRATE};
use hashu_mint::onchain::{OnchainPayments, METHOD as ONCHAIN};
use hashu_mint::tether::{METHOD as USDT, USDC_METHOD as USDC};
use hashu_proxy::audit::ShareAudit;
use hashu_proxy::meter::HashrateMeter;
use hashu_proxy::router::upstream_for_pool_url;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::operator::{ControlledPricer, MintControls};
use crate::orders::{is_order_id, new_order_id, Order, OrderBook};
use crate::paid::{self, CashuScheme, Credential, Price, Rejection, Scheme};

const PAGE: &str = include_str!("checkout.html");

/// The amount picker (unit toggle + stock-sized chips) shared by the
/// checkout and the operator's test mint form. Pages hold a
/// `<script>/*HASHU_AMOUNT_JS*/</script>` slot it is inlined into.
pub(crate) const AMOUNT_JS: &str = include_str!("assets/amount.js");
const AMOUNT_SLOT: &str = "/*HASHU_AMOUNT_JS*/";

/// `page` with the shared amount picker inlined.
pub(crate) fn with_amount_js(page: &str) -> String {
    debug_assert!(page.contains(AMOUNT_SLOT), "page has no amount.js slot");
    page.replacen(AMOUNT_SLOT, AMOUNT_JS, 1)
}

static PAGE_HTML: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| with_amount_js(PAGE));
/// QR reader plus UR decoder, bundled so pages load nothing from a CDN.
/// Built from `assets/scan.src.js`; the pages load it only when someone
/// presses "Scan token".
pub(crate) const SCAN_JS: &str = include_str!("assets/scan.js");

pub(crate) async fn scan_js() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        SCAN_JS,
    )
        .into_response()
}

/// The browser-side change wallet (secp256k1 blinding, NUT-09 unblinding,
/// cashuB encoding, QR), built from `assets/change.src.js`. The checkout
/// loads it to make blank outputs and the order page to unblind change, so
/// the keys to the change never leave the browser.
pub(crate) const CHANGE_JS: &str = include_str!("assets/change.js");

pub(crate) async fn change_js() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        CHANGE_JS,
    )
        .into_response()
}
/// Mint the proofs for a paid quote in-process: blind outputs, have the
/// mint sign them, unblind. Used for custom methods (`usdt`), where cdk
/// 0.16's wallet cannot mint (it misreads the custom quote responses).
async fn mint_in_process(
    s: &CheckoutState,
    quote_id: &str,
    amount_tih: u64,
) -> anyhow::Result<cdk::nuts::Proofs> {
    use cdk::nuts::{MintRequest, PreMintSecrets};
    let unit = CurrencyUnit::Custom("tih".into());
    let keyset = s
        .mint
        .keysets()
        .keysets
        .into_iter()
        .find(|k| k.unit == unit && k.active)
        .ok_or_else(|| anyhow::anyhow!("no active TiH keyset"))?;
    let keys = s
        .mint
        .keyset_pubkeys(&keyset.id)?
        .keysets
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no keys for {}", keyset.id))?
        .keys;
    let amounts: Vec<u64> = keys.iter().map(|(a, _)| u64::from(*a)).collect();
    let premint = PreMintSecrets::random(
        keyset.id,
        Amount::from(amount_tih),
        &SplitTarget::default(),
        &(0u64, amounts).into(),
    )?;
    let resp = s
        .mint
        .process_mint_request(cdk::mint::MintInput::Single(MintRequest {
            quote: cdk::mint::QuoteId::from_str(quote_id)?,
            outputs: premint.blinded_messages(),
            signature: None,
        }))
        .await?;
    Ok(cdk::dhke::construct_proofs(
        resp.signatures,
        premint.rs(),
        premint.secrets(),
        &keys,
    )?)
}

/// Every TiH keyset the mint has published, active or not, so a token from
/// before a rotation still resolves.
pub(crate) async fn all_keysets(wallet: &Wallet) -> Result<Vec<cdk::nuts::KeySetInfo>, cdk::Error> {
    Ok(wallet
        .keysets(cdk::wallet::types::KeysetLoadPolicy::Refresh)
        .await?
        .into_iter()
        .map(|k| cdk::nuts::KeySetInfo {
            id: k.id,
            unit: k.unit,
            active: k.active.unwrap_or(false),
            input_fee_ppk: k.input_fee_ppk,
            final_expiry: k.final_expiry,
        })
        .collect())
}

/// Whether a quote is paid, asked of the mint directly.
async fn quote_paid(s: &CheckoutState, quote_id: &str) -> anyhow::Result<bool> {
    let id = cdk::mint::QuoteId::from_str(quote_id)?;
    let q = s.mint.check_mint_quote(&id).await?;
    let state = match q {
        cdk::mint::MintQuoteResponse::Bolt11(r) => r.state,
        cdk::mint::MintQuoteResponse::Bolt12(_) | cdk::mint::MintQuoteResponse::Onchain(_) => {
            return Ok(false)
        }
        // Custom quotes report what was paid, not a state (cdk 0.18).
        cdk::mint::MintQuoteResponse::Custom { response, .. } => {
            return Ok(response.amount_paid > Amount::ZERO)
        }
    };
    Ok(matches!(
        state,
        MintQuoteState::Paid | MintQuoteState::Issued
    ))
}

/// Open a mint quote for `wallet` and return `(quote id, payment request)`.
///
/// cdk 0.16's wallet cannot request a custom-method (`usdt`) mint quote: it
/// posts the `(method, request)` tuple as a JSON array, which the mint
/// rejects. For those, ask the mint in-process and record the quote in the
/// wallet's store so `wallet.mint` can redeem it as usual.
pub(crate) async fn new_quote(
    s: &CheckoutState,
    wallet: &Wallet,
    method: &str,
    amount_tih: u64,
) -> anyhow::Result<(String, String)> {
    if method == "bolt11" {
        let q = wallet
            .mint_quote(
                method_of(method),
                Some(Amount::from(amount_tih)),
                None,
                None,
            )
            .await?;
        return Ok((q.id, q.request));
    }
    let unit = CurrencyUnit::Custom("tih".into());
    let resp = s
        .mint
        .get_mint_quote(cdk::mint::MintQuoteRequest::Custom {
            method: PaymentMethod::Custom(method.to_string()),
            request: cdk::nuts::MintQuoteCustomRequest {
                amount: Some(Amount::from(amount_tih)),
                unit: unit.clone(),
                description: None,
                pubkey: None,
                extra: Value::Null,
            },
        })
        .await?;
    let cdk::mint::MintQuoteResponse::Custom { response, .. } = resp else {
        anyhow::bail!("unexpected quote response for {method}");
    };
    let id = response.quote.to_string();
    let quote = cdk::wallet::MintQuote::new(
        id.clone(),
        MintUrl::from_str(&s.internal_url)?,
        method_of(method),
        Some(Amount::from(amount_tih)),
        unit,
        response.request.clone(),
        response.expiry.unwrap_or_default(),
        None,
    );
    wallet.localstore.add_mint_quote(quote).await?;
    Ok((id, response.request))
}
/// Checkouts are forgotten this long after they start.
const CHECKOUT_TTL: Duration = Duration::from_secs(24 * 3600);

struct Checkout {
    wallet: Wallet,
    quote_id: String,
    method: String,
    amount_tih: u64,
    price: Option<u64>,
    request: String,
    token: Option<String>,
    /// The token as English words (see [`crate::words`]), made once.
    token_words: Option<String>,
    started: Instant,
}

/// What the checkout routes share.
/// The seller of a mint's vouchers, as the checkout page names them: the
/// party the buyer contracts with, and the terms of sale that apply to
/// purchases and redemptions. A wallet's own terms are separate.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Seller {
    pub name: String,
    /// The seller's terms of sale: an http(s) URL, or `/terms/` when the
    /// mint serves them itself; none when not published.
    pub terms_url: Option<String>,
}

/// What the mine's rentals would add to delivery (Auto purchase; see
/// [`crate::autorent::AutoRent`]).
pub struct Planned {
    /// TH/s the unspent budget would bring online (0: none).
    pub extra_ths: Box<dyn Fn() -> f64 + Send + Sync>,
    /// Seconds until a redemption of that many TiH opened now is filled,
    /// with the rentals the mine would make for it.
    pub finish_s: Box<dyn Fn(f64) -> Option<f64> + Send + Sync>,
}

pub struct CheckoutState {
    /// URL the throwaway wallets reach the mint on (loopback).
    pub internal_url: String,
    /// URL written into tokens: the mint's public URL when one is set.
    pub public_url: String,
    pub controls: Arc<MintControls>,
    pub sats: Option<Arc<ControlledPricer>>,
    pub usdt: Option<Arc<ControlledPricer>>,
    /// Payment methods the mint sells TiH over (`bolt11`, `usdt`).
    pub methods: Vec<String>,
    pub min_redeem_tih: u64,
    pub max_tih: u64,
    pub ledger: Arc<RedemptionLedger>,
    pub mint: Arc<cdk::mint::Mint>,
    pub meter: Arc<HashrateMeter>,
    /// Checkout redemptions and their wallet seeds, for returning change.
    pub orders: Arc<OrderBook>,
    /// The operator's Hashu wallet, linked from the landing and checkout.
    pub app_url: Option<String>,
    /// Redeem only to `stratum+ssl://` or `stratum2+tcp://` pools
    /// (`HASHU_ENCRYPTED_POOLS_ONLY`).
    pub encrypted_pools_only: bool,
    /// Pools redemptions may go to (`HASHU_REDEEM_POOLS`).
    pub redeem_pools: Arc<hashu_mint::pool_allowlist::PoolAllowlist>,
    /// Whether the mints' rigs are down: then a redeemer may stop before
    /// the minimum is delivered (see `hashu_core::availability`).
    pub rigs: Option<Arc<RigsDown>>,
    /// The proxy router, once built: when waiting orders should get a
    /// rig (see [`hashu_proxy::router::RigQueue`]).
    pub router: std::sync::OnceLock<Arc<hashu_proxy::router::Router>>,
    /// What Auto purchase would add, once the mine plans rentals: see
    /// [`Planned`].
    pub planned: std::sync::OnceLock<Planned>,
    /// The on-chain rail, when on: where each order's payment stands.
    pub onchain: Option<OnchainPayments>,
    /// The mine's epochs, when on: payment requests refuse vouchers dated
    /// to an epoch that hasn't started with the plain refusal.
    pub epochs: Option<Arc<hashu_mint::epoch::Epochs>>,
    /// Redemption payment requests (NUT-18) waiting for TiH.
    pub(crate) redeem_requests: crate::redeem_request::RequestBook,
    /// Open purchases paid in sats (see [`crate::sat_buy`]).
    pub(crate) sat_quotes: crate::sat_buy::QuoteBook,
    /// Every redemption's share tree, served to its wallet. Unset: the
    /// shares route answers 404.
    pub audit: Option<Arc<ShareAudit>>,
    /// Open share streams (see [`crate::share_stream`]), capped.
    pub(crate) share_streams: Arc<tokio::sync::Semaphore>,
    /// The mine's wallets at the sat mints the operator trusts (see
    /// [`crate::sat_mints`]). Unset: payment requests are TiH only.
    pub sat_inbox: Option<Arc<crate::sat_mints::SatInbox>>,
    /// The ehash the mine took for TiH from the pools the operator trusts
    /// (see [`crate::ehash_swap`]). Unset: no ehash swaps.
    pub ehash_inbox: Option<Arc<crate::ehash_swap::EhashInbox>>,
    checkouts: Mutex<HashMap<String, Arc<Mutex<Checkout>>>>,
}

impl CheckoutState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        internal_url: String,
        public_url: String,
        controls: Arc<MintControls>,
        sats: Option<Arc<ControlledPricer>>,
        usdt: Option<Arc<ControlledPricer>>,
        methods: Vec<String>,
        min_redeem_tih: u64,
        max_tih: u64,
        ledger: Arc<RedemptionLedger>,
        mint: Arc<cdk::mint::Mint>,
        meter: Arc<HashrateMeter>,
        orders: Arc<OrderBook>,
    ) -> Self {
        Self {
            internal_url,
            public_url,
            controls,
            sats,
            usdt,
            methods,
            min_redeem_tih,
            max_tih,
            ledger,
            mint,
            meter,
            orders,
            app_url: None,
            encrypted_pools_only: false,
            redeem_pools: Default::default(),
            rigs: None,
            router: std::sync::OnceLock::new(),
            planned: std::sync::OnceLock::new(),
            onchain: None,
            epochs: None,
            redeem_requests: Default::default(),
            sat_quotes: Default::default(),
            audit: None,
            share_streams: Arc::new(tokio::sync::Semaphore::new(
                crate::share_stream::MAX_SHARE_STREAMS,
            )),
            sat_inbox: None,
            ehash_inbox: None,
            checkouts: Mutex::new(HashMap::new()),
        }
    }

    /// Take sats from the mints the operator trusts, through `inbox`.
    pub fn with_ehash_inbox(mut self, inbox: Arc<crate::ehash_swap::EhashInbox>) -> Self {
        self.ehash_inbox = Some(inbox);
        self
    }
    pub fn with_sat_inbox(mut self, inbox: Arc<crate::sat_mints::SatInbox>) -> Self {
        self.sat_inbox = Some(inbox);
        self
    }

    pub fn with_app_url(mut self, app_url: Option<String>) -> Self {
        self.app_url = app_url;
        self
    }

    /// Refuse plain `stratum+tcp://` pools when a redeemer changes pools,
    /// as the melter does for new redemptions.
    pub fn with_encrypted_pools_only(mut self, on: bool) -> Self {
        self.encrypted_pools_only = on;
        self
    }

    /// Refuse unlisted pools when a redeemer changes pools, on redeem
    /// requests and on pool checks, as the melter does for new
    /// redemptions.
    pub fn with_pool_allowlist(
        mut self,
        pools: Arc<hashu_mint::pool_allowlist::PoolAllowlist>,
    ) -> Self {
        self.redeem_pools = pools;
        self
    }

    /// Lets redeemers stop early while the rigs are down.
    pub fn with_rigs(mut self, rigs: Arc<RigsDown>) -> Self {
        self.rigs = Some(rigs);
        self
    }

    pub fn with_onchain(mut self, onchain: Option<OnchainPayments>) -> Self {
        self.onchain = onchain;
        self
    }

    pub fn with_audit(mut self, audit: Arc<ShareAudit>) -> Self {
        self.audit = Some(audit);
        self
    }

    pub fn with_epochs(mut self, epochs: Option<Arc<hashu_mint::epoch::Epochs>>) -> Self {
        self.epochs = epochs;
        self
    }

    /// Since when (Unix ms) the rigs filling `r` have been down.
    fn rigs_down_since(&self, r: &hashu_core::redemption::Redemption) -> Option<u64> {
        self.rigs.as_ref()?.down_since(r.supplier.as_deref())
    }

    /// Whether nothing is being delivered to `r` through no fault of the
    /// redeemer: its rigs are down, or the operator paused it. Then the
    /// redeemer may stop before the floor is delivered.
    fn stop_waived(&self, r: &hashu_core::redemption::Redemption) -> bool {
        self.rigs_down_since(r).is_some() || r.paused_by == Some(Pauser::Operator)
    }
}

impl CheckoutState {
    /// NUT-24 payments this mint takes: its own TiH, named by the URL its
    /// tokens carry.
    fn cashu_scheme(&self) -> anyhow::Result<CashuScheme> {
        Ok(CashuScheme::tih(MintUrl::from_str(&self.public_url)?))
    }
}

pub fn router(state: Arc<CheckoutState>) -> axum::Router {
    axum::Router::new()
        .route(
            "/checkout",
            get(|| async { Redirect::permanent("/checkout/") }),
        )
        .route("/checkout/", get(page))
        .route("/checkout/scan.js", get(scan_js))
        .route("/checkout/change.js", get(change_js))
        .route(
            "/checkout/api/info",
            get(info).layer(from_fn(allow_any_origin)),
        )
        .route(
            "/v1/hashu/hashprice",
            get(hashprice).layer(from_fn(allow_any_origin)),
        )
        .route(
            "/v1/hashu/efficiency",
            get(efficiency).layer(from_fn(allow_any_origin)),
        )
        .route("/checkout/api/buy", post(buy))
        .route("/checkout/api/buy/{id}", get(buy_status))
        .route("/checkout/api/token", post(check_token))
        .route("/checkout/api/redeem", post(redeem))
        .route(
            "/checkout/api/redemption/{id}",
            get(redemption).layer(from_fn(allow_any_origin)),
        )
        .route(
            "/checkout/api/redemption/{id}/shares",
            get(shares).layer(from_fn(allow_any_origin)),
        )
        .route(
            "/checkout/api/redemption/{id}/shares/rejected",
            get(rejected_shares).layer(from_fn(allow_any_origin)),
        )
        .route(
            "/checkout/api/redemption/{id}/shares/ws",
            get(crate::share_stream::shares_ws),
        )
        .route(
            "/checkout/api/redemption/{id}/{action}",
            post(redeemer_action)
                .options(preflight)
                .layer(from_fn(allow_any_origin)),
        )
        .route(
            "/checkout/api/pool-check",
            post(pool_check)
                .options(preflight)
                .layer(from_fn(allow_any_origin)),
        )
        .route("/api/redeem", post(paid_redeem))
        .merge(crate::redeem_request::routes())
        .merge(crate::ehash_swap::routes())
        .merge(crate::sat_buy::routes())
        .merge(crate::shared_mine::routes())
        .route("/checkout/order/{id}", get(page))
        .route("/checkout/api/order/{id}", get(order))
        .route("/checkout/api/order/{id}/stop", post(stop_order))
        .with_state(state)
}

/// Lets wallets on other origins (the hashu.me PWA at its own host) read
/// the public, read-only checkout APIs: price and limits, and a
/// redemption's progress by its id. Plain GETs need no preflight. The
/// Cashu `/v1` API gets the same header from cdk-axum.
pub(crate) async fn allow_any_origin(req: axum::extract::Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    res.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        header::HeaderValue::from_static("*"),
    );
    res
}

/// CORS preflight for the redeemer's stop, pause and resume: a wallet on
/// another origin posts JSON there. Anyone may ask; only the holder of the
/// stop secret gets anything done.
pub(crate) async fn preflight() -> Response {
    (
        StatusCode::NO_CONTENT,
        [
            (header::ACCESS_CONTROL_ALLOW_METHODS, "POST, OPTIONS"),
            (header::ACCESS_CONTROL_ALLOW_HEADERS, "content-type"),
            (header::ACCESS_CONTROL_MAX_AGE, "86400"),
        ],
    )
        .into_response()
}

async fn page() -> Html<&'static str> {
    Html(PAGE_HTML.as_str())
}

/// Pool checks running at once: each holds a pool connection for up to
/// [`hashu_proxy::pool_check::CHECK_TIMEOUT`].
static POOL_CHECKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

/// `POST /checkout/api/pool-check` `{pool_url, worker_name,
/// worker_password?}`: dial the pool as the proxy would (TLS or Stratum
/// V2 where the URL says so), subscribe and authorize the worker, and say
/// how it went, before the wallet pays for a redemption. The answer also
/// carries `warning` for a plain `stratum+tcp://` pool and `refused` when
/// this mint takes only encrypted pools (`HASHU_ENCRYPTED_POOLS_ONLY`).
async fn pool_check(State(s): State<Arc<CheckoutState>>, Json(v): Json<Value>) -> Response {
    use hashu_proxy::pool_check::{check_pool_reach, transport_of};
    let field = |k: &str| v[k].as_str().unwrap_or_default().trim().to_string();
    let pool_url = field("pool_url");
    let worker = field("worker_name");
    let password = v["worker_password"].as_str().map(str::to_string);
    if transport_of(&pool_url).is_none() || !hashu_mint::melt::is_routable_pool_url(&pool_url) {
        return err(
            StatusCode::BAD_REQUEST,
            "pool_url must be stratum+tcp://host:port, stratum+ssl://host:port or stratum2+tcp://host[:port]/<authority key>",
        );
    }
    if worker.is_empty() {
        return err(StatusCode::BAD_REQUEST, "worker_name is required");
    }
    // An unlisted pool is refused without dialing it.
    if !s.redeem_pools.allows(&pool_url) {
        return Json(json!({
            "ok": false,
            "refused": true,
            "refusal": hashu_mint::pool_allowlist::unlisted_refusal(&pool_url),
        }))
        .into_response();
    }
    // Anyone can call this, so it must not become a way to reach the
    // mint's own network: only pools on public addresses are dialed.
    if let Err(why) = public_pool_host(&pool_url).await {
        return err(StatusCode::BAD_REQUEST, why);
    }
    let Ok(_permit) = POOL_CHECKS.try_acquire() else {
        return err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many pool checks right now; try again in a few seconds",
        );
    };
    // Dial only public addresses, and the one checked above resolves to
    // again at dial time: a DNS answer that changed since is refused.
    let check = check_pool_reach(
        &pool_url,
        &worker,
        password.as_deref(),
        hashu_proxy::upstream::Reach::PublicOnly,
    )
    .await;
    tracing::info!(pool_url = %pool_url, ok = check.ok, transport = ?check.transport, error = ?check.error, "pool check");
    let mut out = serde_json::to_value(&check).unwrap_or_default();
    let refused = s.encrypted_pools_only && !check.encrypted;
    out["refused"] = json!(refused);
    if refused {
        out["refusal"] = json!(hashu_mint::melt::unencrypted_refusal(&pool_url));
    }
    Json(out).into_response()
}

/// `Ok` when every address the pool's host resolves to is a public one.
async fn public_pool_host(pool_url: &str) -> Result<(), String> {
    let rest = pool_url.split_once("://").map_or(pool_url, |(_, r)| r);
    let hostport = rest.split('/').next().unwrap_or_default();
    let target = match hostport.rsplit_once(':') {
        Some((_, p)) if !p.contains(']') && p.parse::<u16>().is_ok() => hostport.to_string(),
        // Stratum V2 without a port: the SV2 default.
        _ => format!("{hostport}:3336"),
    };
    let addrs: Vec<std::net::SocketAddr> = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::lookup_host(target),
    )
    .await
    .map_err(|_| "pool host did not resolve in time".to_string())?
    .map_err(|e| format!("pool host does not resolve: {e}"))?
    .collect();
    if addrs.is_empty() {
        return Err("pool host does not resolve".into());
    }
    if addrs.iter().any(|a| !is_public_ip(a.ip())) {
        return Err("pool host is not a public address".into());
    }
    Ok(())
}

use hashu_proxy::upstream::is_public_ip;

pub(crate) fn err(code: StatusCode, msg: impl ToString) -> Response {
    (code, Json(json!({ "error": msg.to_string() }))).into_response()
}

pub(crate) async fn fresh_wallet(url: &str) -> anyhow::Result<Wallet> {
    let seed: [u8; 64] = std::array::from_fn(|_| rand::random());
    let db = cdk_sqlite::wallet::memory::empty().await?;
    Ok(Wallet::new(
        url,
        CurrencyUnit::Custom("tih".into()),
        Arc::new(db),
        seed,
        None,
    )?)
}

/// A QR code as a compact SVG: one path, each row's dark runs as
/// rectangles, so an animated token QR stays a few KB per frame.
pub(crate) fn qr_svg(data: &str) -> Option<String> {
    let code =
        qrcode::QrCode::with_error_correction_level(data.as_bytes(), qrcode::EcLevel::L).ok()?;
    let w = code.width();
    let colors = code.to_colors();
    let quiet = 4;
    let size = w + 2 * quiet;
    let mut d = String::new();
    for y in 0..w {
        let mut x = 0;
        while x < w {
            if colors[y * w + x] == qrcode::Color::Dark {
                let start = x;
                while x < w && colors[y * w + x] == qrcode::Color::Dark {
                    x += 1;
                }
                d.push_str(&format!(
                    "M{} {}h{}v1h-{}z",
                    start + quiet,
                    y + quiet,
                    x - start,
                    x - start
                ));
            } else {
                x += 1;
            }
        }
    }
    Some(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}" shape-rendering="crispEdges"><rect width="{size}" height="{size}" fill="#fff"/><path fill="#000" d="{d}"/></svg>"##
    ))
}

/// One proof per set bit of the amount. The cdk wallet's default split
/// keeps several proofs of each size for making change, which only makes
/// a token we hand over longer (and its QR code harder to scan).
pub(crate) fn fewest_proofs(amount_tih: u64) -> SplitTarget {
    SplitTarget::Values(
        (0..64)
            .filter(|b| amount_tih >> b & 1 == 1)
            .map(|b| Amount::from(1u64 << b))
            .collect(),
    )
}

/// QR frames for a Cashu token. A short token is one plain QR code; a
/// longer one becomes an animated `ur:bytes` QR (one SVG per frame), which
/// Cashu wallets such as Cashu.me scan frame by frame.
pub(crate) fn token_qr_frames(token: &str) -> Vec<String> {
    const STATIC_MAX: usize = 600;
    const FRAGMENT: usize = 200;
    if token.len() <= STATIC_MAX {
        return qr_svg(token).into_iter().collect();
    }
    crate::ur::ur_bytes_parts(token.as_bytes(), FRAGMENT)
        .iter()
        .filter_map(|part| qr_svg(part))
        .collect()
}

fn method_of(name: &str) -> PaymentMethod {
    match name {
        "bolt11" => PaymentMethod::Known(KnownMethod::Bolt11),
        other => PaymentMethod::Custom(other.to_string()),
    }
}

/// Joules in one kWh.
const J_PER_KWH: f64 = 3.6e6;

/// J/TiH at `j_per_th` (1 TiH = 2^40 hashes ≈ 1.0995 TH).
fn j_per_tih(j_per_th: f64) -> f64 {
    j_per_th * HASHES_PER_TIH as f64 / 1e12
}

/// `GET /v1/hashu/efficiency`: the mine's efficiency now, as its operator
/// states it per rig (see [`hashu_proxy::efficiency`]). The mine measures
/// hashrate, never power, so this is the operator's word, not a
/// measurement. `j_per_th` is the hashrate-weighted J/TH of the rigs
/// filling this mine's orders (TH = 10^12 hashes); it is null unless every
/// one of them has a stated efficiency, and the mine assumes none.
/// Vouchers not yet redeemed are not mined yet: this is the energy they
/// would take at today's rigs (`j_per_tih` × TiH; `/ 3.6e6` for kWh).
async fn efficiency(State(s): State<Arc<CheckoutState>>) -> Response {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(efficiency_json(&s)),
    )
        .into_response()
}

pub(crate) fn efficiency_json(s: &CheckoutState) -> Value {
    let rigs = s
        .router
        .get()
        .map(|r| r.operator_rig_rates())
        .unwrap_or_default();
    let c = s.controls.rig_efficiency.current(&rigs);
    json!({
        // Who the figure comes from: the operator's statement per rig.
        "basis": "operator_stated",
        "j_per_th": c.j_per_th,
        "j_per_tih": c.j_per_th.map(j_per_tih),
        // Power the rigs draw now at that efficiency.
        "watts": c.watts,
        "hashrate_hs": c.hashrate_hs,
        // Rigs with a measured rate, and how many have a stated J/TH.
        "rigs": c.rigs,
        "rigs_stated": c.rigs_stated,
    })
}

/// Energy behind a redemption's delivered work: each share at the
/// efficiency stated for the rig that mined it, when it was credited.
/// Null unless every credited share came from a rig with one.
fn delivered_efficiency_json(s: &CheckoutState, rid: &RedemptionId, filled_tih: f64) -> Value {
    let Some(j) = s
        .controls
        .rig_efficiency
        .delivered(rid)
        .and_then(|d| d.j_per_th())
    else {
        return Value::Null;
    };
    json!({
        "basis": "operator_stated",
        "j_per_th": j,
        "j_per_tih": j_per_tih(j),
        "kwh": j_per_tih(j) * filled_tih / J_PER_KWH,
    })
}

/// What [`info`] says of the epoch on sale, or null with epochs off or
/// before the chain is read.
fn epoch_sales_json(s: &CheckoutState) -> Value {
    let Some((e, clock)) = s.epochs.as_deref().and_then(|e| Some((e, e.clock()?))) else {
        return Value::Null;
    };
    let now_s = now_ms() / 1000;
    let closed = e.current_sales_closed();
    json!({
        "epoch": clock.current(),
        "ends_at": now_s + clock.blocks_left() * hashu_core::epoch::TARGET_BLOCK_SECS,
        "sales_close_at": e.current_sales_close_at(now_s),
        "closed": closed.is_some(),
        "closed_reason": closed,
    })
}

/// `GET /v1/hashu/hashprice`: the rate the mine sells hashes at, per epoch
/// it sells. Each row is what a purchase of that epoch's hashes is billed
/// now: future-epoch quotes go through the same pricer as current ones,
/// only checked against that epoch's capacity instead of the live stock,
/// so every epoch shows the same rate today. Without epochs there is one
/// row, `epoch: null`, for the mine's undated vouchers. Prices are per PiH
/// (2^50 hashes = 1,024 TiH); null where that rail is off.
async fn hashprice(State(s): State<Arc<CheckoutState>>) -> Json<Value> {
    let msat = s.sats.as_deref().and_then(crate::operator::msat_per_pih);
    let usdt = s.usdt.as_deref().and_then(crate::operator::usdt_per_pih);
    let row = |epoch: Option<u64>, current: bool| {
        json!({
            "epoch": epoch,
            "current": current,
            "msat_per_pih": msat,
            "usdt_per_pih": usdt,
            "sats_per_th_day": msat.map(|m| hashu_core::denom::sats_per_th_day(m as f64)),
        })
    };
    let now_s = now_ms() / 1000;
    let clocked = s.epochs.as_deref().and_then(|e| Some((e, e.clock()?)));
    let rates: Vec<Value> = match (&s.epochs, clocked) {
        (None, _) => vec![row(None, true)],
        // Epochs on, chain not read yet: no epoch to price.
        (Some(_), None) => Vec::new(),
        (Some(_), Some((e, clock))) => {
            let current = clock.current();
            let plan = e.plan().unwrap_or_default();
            (current..=e.last_epoch().unwrap_or(current))
                .map(|n| {
                    let mut r = row(Some(n), n == current);
                    let at = |epoch| now_s + (clock.hours_until(epoch) * 3600.0) as u64;
                    r["starts_at"] = json!(at(n));
                    r["ends_at"] = json!(at(n + 1));
                    r["free_tih"] = json!(plan
                        .iter()
                        .find(|p| p.epoch == n)
                        .map(|p| p.free_tih.floor() as u64));
                    r
                })
                .collect()
        }
    };
    Json(json!({
        "unit": "tih",
        "tih_per_pih": hashu_core::denom::TIH_PER_PIH,
        "issuance_paused": s.controls.issuance_paused(),
        "rates": rates,
    }))
}

async fn info(State(s): State<Arc<CheckoutState>>) -> Json<Value> {
    let cap = s.controls.capacity.snapshot(hashu_mint::capacity::now_ms());
    Json(json!({
        // TiH the rented hashrate can still deliver beyond what is owed;
        // null when the mint does not cap sales.
        "available_tih": cap.available_tih,
        // Unrounded capacity − owed (0 when oversold), and the smallest
        // purchase (2^12 TiH). With 0 < headroom < min the mint is sold out
        // only because of that minimum.
        "headroom_tih": cap.headroom_tih.max(0.0),
        "min_buy_tih": MIN_PURCHASE_TIH,
        "below_min": cap.below_min,
        // allocated + available = total capacity (rented TH/s × hours
        // left); allocated is TiH already sold or still being delivered.
        "capacity_tih": cap.capacity_tih,
        "allocated_tih": cap.owed_tih,
        // No rented TH/s or rental end time here: this page is public,
        // and those would show resellers how much hashrate is rented and
        // when it runs out. The operator API has both.
        "issuance_paused": s.controls.issuance_paused(),
        // With epochs on: the epoch a purchase here buys, when it ends
        // (estimated: redeem by then), and when its sales close before
        // that (null: they don't). Closed: this page sells nothing until
        // the next epoch starts.
        "epoch": epoch_sales_json(&s),
        "methods": s.methods,
        // On-chain rail: `{network, confirmations, min_sats}`; null when off.
        "onchain": s.onchain.as_ref().map(|o| json!({
            "network": o.account().network().to_string(),
            "confirmations": o.config().confirmations,
            "min_sats": o.config().min_sats.max(546),
        })),
        // Prices per PiH (2^50 hashes = 1,024 TiH, #90), plus the same
        // Lightning price in sats per TH/s per day for comparison.
        "msat_per_pih": s.sats.as_deref().and_then(crate::operator::msat_per_pih),
        // The Lightning price by purchase size (one tier unless priced
        // from planned rentals): `[{up_to_tih, msat_per_pih}]`.
        "price_tiers": s.sats.as_deref().map(crate::operator::msat_tiers).unwrap_or_default(),
        "usdt_per_pih": s.usdt.as_deref().and_then(crate::operator::usdt_per_pih),
        "usdt_price_tiers": s.usdt.as_deref().map(crate::operator::usdt_tiers).unwrap_or_default(),
        "sats_per_th_day": s.sats.as_deref().and_then(crate::operator::msat_per_pih).map(|m| hashu_core::denom::sats_per_th_day(m as f64)),
        "tih_per_pih": hashu_core::denom::TIH_PER_PIH,
        "tih_per_thh": hashu_core::denom::TIH_PER_THH,
        // Sat mints whose ecash pays a redemption request (operator's
        // choice); empty: TiH only.
        "sat_mints": if s.sat_inbox.is_some() && s.methods.iter().any(|m| m == "bolt11") {
            s.controls.trusted_sat_mints()
        } else {
            Vec::new()
        },
        // True when the mine holds sats it takes and melts them in
        // batches: a sat purchase then costs the invoice's sats, no fee.
        "sats_held": s.controls.sat_melt_at_sats().is_some(),
        // Ehash pools whose ehash this mine swaps for TiH at
        // POST /checkout/api/ehash/swap (operator's choice); empty: none.
        "ehash_mints": if s.ehash_inbox.is_some() {
            s.controls.trusted_ehash_mints()
        } else {
            Vec::new()
        },
        // Ehash pools whose redemptions this mine mines to its own key and
        // passes on (melt request field `ehash_sweep`); empty: none.
        "ehash_sweep": crate::sweep::installed()
            .map(|w| hashu_mint::sweep::Sweeper::mints(w.as_ref()))
            .unwrap_or_default(),
        "min_redeem_tih": s.min_redeem_tih,
        // Backup pools a redemption may list after its own (melt request
        // field `fallback_pools`).
        "max_fallback_pools": hashu_core::redemption::MAX_FALLBACK_POOLS,
        // POST /checkout/api/pool-check tests a pool and worker before
        // the wallet pays for a redemption.
        "pool_check": true,
        // When true, redemption pools must be stratum+ssl:// or
        // stratum2+tcp:// (HASHU_ENCRYPTED_POOLS_ONLY).
        "encrypted_pools_only": s.encrypted_pools_only,
        // Pools redemptions may go to (HASHU_REDEEM_POOLS), as `host` or
        // `host:port`; null: any pool.
        "redeem_pools": s.redeem_pools.listed(),
        // Melt requests may carry `stop_hash`; its secret stops, pauses
        // and resumes the redemption at
        // `POST /checkout/api/redemption/{id}/{stop,pause,resume}`.
        "redeemer_controls": true,
        "max_tih": s.max_tih,
        "mint_url": s.public_url,
        // The operator's Hashu wallet; null when it runs none.
        "app_url": s.app_url,
        // `{name, terms_url}`: who sells these vouchers and their terms of
        // sale (HASHU_SELLER_NAME or the operator's saved name, and
        // HASHU_TERMS_URL or `/terms/` with HASHU_TERMS_FILE); null when
        // unset.
        "seller": s.controls.terms.seller(),
        "hashes_per_tih": HASHES_PER_TIH as f64,
        // The operator-stated efficiency of the rigs now (see
        // GET /v1/hashu/efficiency); its j_per_th is null unless every rig
        // has one.
        "efficiency": efficiency_json(&s),
        "delivery": delivery_json(&s, &cap.live),
    }))
}

/// Window the fallback delivery estimate averages hashrate over.
const ETA_WINDOW: Duration = Duration::from_secs(300);

/// What a delivery estimate needs: the hashrate that fills this mint's
/// redemptions and when a new one would be filled.
///
/// The hashrate is the summed per-rig EWMA of the rigs that serve this
/// mint's orders (`Router::operator_hashrate`, the same figure capacity
/// sizes the live stock from). It leaves out supplier rigs and rigs only
/// passing through to their home pools, which never fill these orders.
/// Rented rigs mine through the proxy, so they are already in it; their
/// declared TH/s is not added again. Without a live source (tests and
/// tools) it falls back to all accepted work over [`ETA_WINDOW`].
fn delivery_json(s: &CheckoutState, live: &LiveView) -> Value {
    let rig_queue = s.router.get().map(|r| r.rig_queue(None));
    let (hashrate_hs, source, window) = live_rate(s, live);
    let planned = s.planned.get();
    let available_hs = available_rate(s, hashrate_hs);
    let mut curve = s
        .router
        .get()
        .map(|r| finish_curve(r, s.min_redeem_tih, CURVE_MAX_TIH))
        .unwrap_or_default();
    if let Some(p) = planned {
        with_rentals(&mut curve, s.min_redeem_tih, CURVE_MAX_TIH, |tih| {
            (p.finish_s)(tih)
        });
    }
    json!({
        "hashrate_hs": hashrate_hs,
        // The hashrate now plus what the mine would rent with its unspent
        // budget (Auto purchase on); null when it would rent nothing.
        "available_hashrate_hs": available_hs,
        // "operator_rigs": summed per-rig EWMA (window_s = its time
        // constant); "all_shares": every accepted share over window_s.
        "hashrate_source": source,
        "window_s": window.as_secs(),
        // No TiH still owed or count of open redemptions: this page is
        // public, and finish_curve already counts them. The operator API
        // has both.
        // Rigs filling this mint's orders now; null without a router.
        "rigs": rig_queue.as_ref().map(|q| q.rigs),
        // Seconds until a redemption opened now gets its first rig: 0 when
        // one is free, more when every rig is busy with earlier orders,
        // null when there is no estimate (no rigs, or no router).
        "start_in_s": rig_queue.as_ref().and_then(|q| q.new_order_start_s),
        // The shortest a redemption runs: rigs are shared by redemption
        // size, none faster than this (older wallets' fallback ETA).
        "min_run_s": hashu_proxy::router::TARGET_RUN.as_secs(),
        // [[tih, seconds], ...]: when a redemption of that many TiH opened
        // now should be filled, alongside the open ones and if no other
        // comes in, under the router's rules (whole rigs, turns, shares
        // by size). Amounts double from the smallest redemption; it stops where there is no estimate. Read an amount's ETA off it by interpolating. Empty
        // without a router or rigs.
        // With Auto purchase on, each point counts the rigs the mine would
        // rent for that redemption.
        "finish_curve": curve,
        // Unix ms since every rig has been offline past DOWN_AFTER: the
        // mine refuses new redemptions until one reconnects. Null while up.
        "rigs_down_since_ms": s.rigs.as_ref().and_then(|r| r.down_since(None)),
    })
}

/// The hashrate filling this mint's orders, H/s, where it comes from and
/// over what window (see [`delivery_json`]).
fn live_rate(s: &CheckoutState, live: &LiveView) -> (Option<f64>, &'static str, Duration) {
    if live.available {
        (
            Some(live.measured_ths * 1e12),
            "operator_rigs",
            hashu_proxy::router::RIG_RATE_TAU,
        )
    } else {
        (s.meter.rate_over(ETA_WINDOW), "all_shares", ETA_WINDOW)
    }
}

/// `live_hs` plus what the mine would rent with its unspent budget (Auto
/// purchase on), H/s; `None` when it would rent nothing.
fn available_rate(s: &CheckoutState, live_hs: Option<f64>) -> Option<f64> {
    let extra_hs = s.planned.get().map_or(0.0, |p| (p.extra_ths)() * 1e12);
    (extra_hs > 0.0).then(|| live_hs.unwrap_or(0.0) + extra_hs)
}

/// What anyone may see of the mine's status: its build and how much
/// hashrate it has now and could have (no redemptions, counts or sizes).
pub(crate) fn public_status_json(s: &CheckoutState) -> Value {
    let cap = s.controls.capacity.snapshot(hashu_mint::capacity::now_ms());
    let (hashrate_hs, _, _) = live_rate(s, &cap.live);
    json!({
        "version": hashu_core::build::VERSION,
        "commit": hashu_core::build::GIT_COMMIT,
        "hashrate_hs": hashrate_hs,
        "available_hashrate_hs": available_rate(s, hashrate_hs),
    })
}

/// Where [`finish_curve`] stops at the latest: 2^40 TiH (a wallet may
/// hold more than one purchase's worth; points past ~90 days' work drop
/// out anyway).
const CURVE_MAX_TIH: u64 = 1 << 40;

/// `[tih, seconds]` points for [`delivery_json`]'s `finish_curve`: from
/// `min_tih` (at least 1) doubling up to `max_tih`, which ends it, as far
/// as there are estimates. Log-spaced like the wallet's amount slider.
fn finish_curve(router: &hashu_proxy::router::Router, min_tih: u64, max_tih: u64) -> Vec<[f64; 2]> {
    curve_points(min_tih, max_tih, |h| router.new_order_finishes(None, h))
}

/// [`finish_curve`] with `finishes` (seconds per amount in hashes).
fn curve_points(
    min_tih: u64,
    max_tih: u64,
    finishes: impl FnOnce(&[f64]) -> Vec<Option<f64>>,
) -> Vec<[f64; 2]> {
    let min_tih = min_tih.max(1);
    let mut amounts = Vec::new();
    let mut a = min_tih;
    while a < max_tih {
        amounts.push(a);
        a = a.saturating_mul(2);
    }
    amounts.push(max_tih.max(min_tih));
    let hashes: Vec<f64> = amounts
        .iter()
        .map(|a| *a as f64 * HASHES_PER_TIH as f64)
        .collect();
    amounts
        .iter()
        .zip(finishes(&hashes))
        .map_while(|(a, f)| Some([*a as f64, f?]))
        .collect()
}

/// Takes the sooner of each `curve` point and `planned` (seconds with the
/// rentals the mine would make for that many TiH), and adds points
/// `planned` reaches past the curve's end (no rigs now, or too slow).
fn with_rentals(
    curve: &mut Vec<[f64; 2]>,
    min_tih: u64,
    max_tih: u64,
    planned: impl Fn(f64) -> Option<f64>,
) {
    let router: Vec<[f64; 2]> = std::mem::take(curve);
    let mut a = min_tih.max(1);
    let mut i = 0;
    loop {
        let tih = a as f64;
        let here = router.get(i).filter(|p| p[0] == tih).map(|p| p[1]);
        if here.is_some() {
            i += 1;
        }
        let best = match (here, planned(tih)) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        };
        let Some(sec) = best else { break };
        curve.push([tih, sec]);
        if a >= max_tih {
            break;
        }
        a = a.saturating_mul(2).min(max_tih);
    }
}

async fn buy(State(s): State<Arc<CheckoutState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
    };
    let Some(amount) = v["amount_tih"]
        .as_u64()
        .filter(|a| *a >= MIN_PURCHASE_TIH && *a <= s.max_tih)
    else {
        return err(
            StatusCode::BAD_REQUEST,
            format!("amount_tih must be {MIN_PURCHASE_TIH} to {}", s.max_tih),
        );
    };
    let method = v["method"].as_str().unwrap_or("bolt11").to_string();
    if !s.methods.contains(&method) {
        return err(
            StatusCode::BAD_REQUEST,
            format!("this mine does not sell over {method}"),
        );
    }
    if s.controls.issuance_paused() {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "the operator has paused sales; try again later",
        );
    }
    if let Some(why) = s.controls.current_epoch_closed() {
        return err(StatusCode::SERVICE_UNAVAILABLE, why);
    }
    if let Err(e) = s
        .controls
        .capacity
        .check(amount, hashu_mint::capacity::now_ms())
    {
        return err(StatusCode::CONFLICT, e);
    }

    let wallet = match fresh_wallet(&s.internal_url).await {
        Ok(w) => w,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let quote = match new_quote(&s, &wallet, &method, amount).await {
        Ok(q) => q,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("mint refused the quote: {e}"),
            )
        }
    };
    let price = match method.as_str() {
        "bolt11" | ONCHAIN => s.sats.as_ref().and_then(|p| p.quote(amount).ok()),
        USDT | USDC => s.usdt.as_ref().and_then(|p| p.quote(amount).ok()),
        _ => None,
    };
    let id = quote.0.clone();
    let c = Checkout {
        wallet,
        quote_id: quote.0.clone(),
        method,
        amount_tih: amount,
        price,
        request: quote.1.clone(),
        token: None,
        token_words: None,
        started: Instant::now(),
    };
    let body = checkout_json(&s, &id, &c, "unpaid");
    {
        let mut map = s.checkouts.lock().await;
        map.retain(|_, c| {
            c.try_lock()
                .map(|c| c.started.elapsed() < CHECKOUT_TTL)
                .unwrap_or(true)
        });
        map.insert(id.clone(), Arc::new(Mutex::new(c)));
    }
    tracing::info!(quote = %id, amount_tih = amount, "checkout started");
    Json(body).into_response()
}

fn checkout_json(s: &CheckoutState, id: &str, c: &Checkout, state: &str) -> Value {
    // On-chain: what the order's address has received so far.
    let onchain = (c.method == ONCHAIN)
        .then(|| {
            let address = onchain_address(&c.request)?;
            s.onchain.as_ref()?.progress(address).map(|p| {
                json!({
                    "address": address,
                    "amount_sats": p.amount_sats,
                    "received_sats": p.received_sats,
                    "confirmed_sats": p.confirmed_sats,
                    "confirmations": p.confirmations,
                })
            })
        })
        .flatten();
    let qr_data = if c.method == "bolt11" {
        format!("lightning:{}", c.request)
    } else {
        c.request.clone()
    };
    json!({
        "id": id,
        "method": c.method,
        "amount_tih": c.amount_tih,
        // sats for bolt11, micro-USDT/USDC for usdt/usdc
        "price": c.price,
        "request": c.request,
        "qr_svg": qr_svg(&qr_data),
        "state": state,
        "token": c.token,
        "token_qr": c.token.as_deref().map(token_qr_frames),
        "token_words": c.token_words,
        "onchain": onchain,
    })
}

/// The address in a BIP-21 `bitcoin:<address>?…` request.
fn onchain_address(request: &str) -> Option<&str> {
    let rest = request.strip_prefix("bitcoin:")?;
    Some(rest.split_once('?').map_or(rest, |(a, _)| a))
}

async fn buy_status(State(s): State<Arc<CheckoutState>>, Path(id): Path<String>) -> Response {
    let Some(entry) = s.checkouts.lock().await.get(&id).cloned() else {
        return err(StatusCode::NOT_FOUND, "unknown checkout");
    };
    let mut c = entry.lock().await;
    if c.token.is_some() {
        return Json(checkout_json(&s, &id, &c, "issued")).into_response();
    }
    let custom = c.method != "bolt11";
    let paid = if custom {
        quote_paid(&s, &c.quote_id).await.map_err(|e| e.to_string())
    } else {
        c.wallet
            .check_mint_quote_status(&c.quote_id)
            .await
            .map(|q| matches!(q.state, MintQuoteState::Paid | MintQuoteState::Issued))
            .map_err(|e| e.to_string())
    };
    match paid {
        Ok(true) => {}
        Ok(false) => return Json(checkout_json(&s, &id, &c, "unpaid")).into_response(),
        Err(e) => return err(StatusCode::BAD_GATEWAY, e),
    }
    let minted = if custom {
        mint_in_process(&s, &c.quote_id, c.amount_tih)
            .await
            .map_err(|e| e.to_string())
    } else {
        c.wallet
            .mint(&c.quote_id, fewest_proofs(c.amount_tih), None)
            .await
            .map_err(|e| e.to_string())
    };
    let proofs = match minted {
        Ok(p) => p,
        Err(e) => {
            return err(
                StatusCode::BAD_GATEWAY,
                format!("paid, but minting failed: {e}"),
            )
        }
    };
    let mint_url = match MintUrl::from_str(&s.public_url) {
        Ok(u) => u,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let token = Token::new(
        mint_url,
        proofs,
        Some("Hashu TiH".into()),
        CurrencyUnit::Custom("tih".into()),
    );
    let token = token.to_string();
    c.token_words = crate::words::to_words(&token);
    c.token = Some(token);
    tracing::info!(quote = %id, amount_tih = c.amount_tih, "checkout paid; token issued");
    Json(checkout_json(&s, &id, &c, "issued")).into_response()
}

pub(crate) async fn redeem(State(s): State<Arc<CheckoutState>>, body: Bytes) -> Response {
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
    };
    let target = match RedeemTarget::from_json(&v) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let blanks = match blank_outputs(&v) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let stop_hash = match stop_hash(&v) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let raw_token = v["token"].as_str().unwrap_or_default();
    let wallet = match fresh_wallet(&s.internal_url).await {
        Ok(w) => w,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    // Refuse a token we can't redeem before spending any of it.
    let checked = match inspect_token(&wallet, raw_token).await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let amount = checked.unspent_tih;
    if amount == 0 {
        return TokenProblem::new(TokenIssue::Spent).into_response();
    }
    if amount < s.min_redeem_tih {
        return err(
            StatusCode::BAD_REQUEST,
            format!("redeem at least {} TiH", s.min_redeem_tih),
        );
    }
    spend_for_hashrate(&s, &wallet, checked, &target, blanks, stop_hash).await
}

/// Most blank outputs a redemption may send: enough for change up to 2^64.
const MAX_BLANKS: usize = 64;

/// The optional `outputs` field: NUT-08 blank outputs made by the
/// redeemer's own wallet (the checkout page makes them in the browser).
/// The mint signs the redemption's change on them, so only their maker can
/// unblind it. Without them, an early settle returns nothing.
pub(crate) fn blank_outputs(v: &Value) -> Result<Option<Vec<cdk::nuts::BlindedMessage>>, Response> {
    match &v["outputs"] {
        Value::Null => Ok(None),
        o => {
            let outs: Vec<cdk::nuts::BlindedMessage> = serde_json::from_value(o.clone())
                .map_err(|e| err(StatusCode::BAD_REQUEST, format!("bad outputs: {e}")))?;
            if outs.len() > MAX_BLANKS {
                return Err(err(
                    StatusCode::BAD_REQUEST,
                    format!("at most {MAX_BLANKS} blank outputs"),
                ));
            }
            Ok((!outs.is_empty()).then_some(outs))
        }
    }
}

/// The optional `stop_hash` field: hex SHA-256 of a 32-byte stop secret
/// only the redeemer knows (the checkout page derives it from the key in
/// the order link's `#fragment`). Showing the secret to
/// `POST /checkout/api/order/{id}/stop` stops the redemption early.
pub(crate) fn stop_hash(v: &Value) -> Result<Option<String>, Response> {
    match &v["stop_hash"] {
        Value::Null => Ok(None),
        Value::String(h)
            if h.len() == 64 && h.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) =>
        {
            Ok(Some(h.clone()))
        }
        _ => Err(err(
            StatusCode::BAD_REQUEST,
            "stop_hash must be 64 lowercase hex characters",
        )),
    }
}

/// `POST /api/redeem`, paid per NUT-24: redeem a TiH voucher sent in the
/// `X-Cashu` header, as hashrate to the pool in the JSON body
/// `{ pool_url, worker_name, worker_password?, amount_tih?, outputs?,
/// stop_hash? }`, where `outputs` are blank outputs for change (see
/// [`blank_outputs`]) and `stop_hash` lets the caller stop it early (see
/// [`stop_hash`]).
///
/// Without `X-Cashu` it answers `402` with a NUT-18 request for
/// `amount_tih` (default: the smallest redemption) in unit `tih` from this
/// mint. With one, the token must be a `cashuB` token from this mint, in
/// `tih`, worth at least `amount_tih`, or the answer is `400`. Every
/// unspent TiH in the token is redeemed, so sending more than asked buys
/// more hashrate rather than tipping the mint.
pub(crate) async fn paid_redeem(
    State(s): State<Arc<CheckoutState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let v: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
        }
    };
    let target = match RedeemTarget::from_json(&v) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let blanks = match blank_outputs(&v) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let stop_hash = match stop_hash(&v) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let amount_tih = match &v["amount_tih"] {
        Value::Null => s.min_redeem_tih,
        n => match n.as_u64().filter(|a| *a > 0) {
            Some(a) => a,
            None => {
                return err(
                    StatusCode::BAD_REQUEST,
                    "amount_tih must be a positive integer",
                )
            }
        },
    };
    if amount_tih < s.min_redeem_tih {
        return err(
            StatusCode::BAD_REQUEST,
            format!("redeem at least {} TiH", s.min_redeem_tih),
        );
    }
    let price = Price {
        amount_tih,
        description: format!(
            "{amount_tih} TiH of hashrate to {} as {}",
            target.pool_url, target.worker
        ),
    };
    let cashu = match s.cashu_scheme() {
        Ok(c) => c,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let schemes: [&dyn Scheme; 1] = [&cashu];
    let raw = match paid::credential(&headers, &schemes) {
        None => return paid::payment_required(&price, &schemes),
        Some(Credential::Cashu(raw)) => raw,
    };
    if let Err(r) = cashu.accept(&raw, &price) {
        return r.into_response();
    }
    let wallet = match fresh_wallet(&s.internal_url).await {
        Ok(w) => w,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    // Same checks as the page before anything is spent: the face value
    // passed, now count only what the mint says is unspent.
    let checked = match inspect_token(&wallet, &raw).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    if checked.unspent_tih < amount_tih {
        return Rejection::Insufficient {
            have: checked.unspent_tih,
            need: amount_tih,
        }
        .into_response();
    }
    spend_for_hashrate(&s, &wallet, checked, &target, blanks, stop_hash).await
}

/// Where a redemption sends its hashrate.
pub(crate) struct RedeemTarget {
    pub pool_url: String,
    pub worker: String,
    pub password: Option<String>,
    /// Pools to fail over to, in order (see `HashrateRequest`).
    pub fallbacks: Vec<hashu_core::redemption::PoolTarget>,
}

impl RedeemTarget {
    /// `{ pool_url, worker_name, worker_password?, fallback_pools? }` from
    /// a request body. `fallback_pools` is a list of `{ pool_url,
    /// worker_name, worker_password? }`; entries with an empty URL are
    /// skipped.
    #[allow(clippy::result_large_err)]
    pub(crate) fn from_json(v: &Value) -> Result<Self, Response> {
        let mut t = Self::primary_from_json(v)?;
        let list = match &v["fallback_pools"] {
            Value::Null => Vec::new(),
            Value::Array(a) => a.clone(),
            _ => {
                return Err(err(
                    StatusCode::BAD_REQUEST,
                    "fallback_pools must be a list",
                ))
            }
        };
        for (i, p) in list.iter().enumerate() {
            if p["pool_url"].as_str().unwrap_or_default().trim().is_empty() {
                continue;
            }
            let f = Self::primary_from_json(p).map_err(|_| {
                err(
                    StatusCode::BAD_REQUEST,
                    format!("backup pool {}: needs a stratum+tcp://, stratum+ssl:// or stratum2+tcp:// URL, and a worker name", i + 1),
                )
            })?;
            t.fallbacks.push(hashu_core::redemption::PoolTarget {
                pool_url: f.pool_url,
                worker_name: f.worker,
                worker_password: f.password,
            });
        }
        let max = hashu_core::redemption::MAX_FALLBACK_POOLS;
        if t.fallbacks.len() > max {
            return Err(err(
                StatusCode::BAD_REQUEST,
                format!("at most {max} backup pools"),
            ));
        }
        Ok(t)
    }

    #[allow(clippy::result_large_err)]
    fn primary_from_json(v: &Value) -> Result<Self, Response> {
        let field = |k: &str| v[k].as_str().unwrap_or_default().trim().to_string();
        let pool_url = field("pool_url");
        let worker = field("worker_name");
        if upstream_for_pool_url(&pool_url).is_none() {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "pool must be stratum+tcp://host:port, stratum+ssl://host:port or stratum2+tcp://host[:port]/<authority key>",
            ));
        }
        if worker.is_empty() {
            return Err(err(StatusCode::BAD_REQUEST, "worker name is required"));
        }
        // Optional; the proxy sends `x` without one.
        let password = Some(field("worker_password")).filter(|p| !p.is_empty());
        Ok(Self {
            pool_url,
            worker,
            password,
            fallbacks: Vec::new(),
        })
    }
}

/// Melt every unspent proof of `checked` as hashrate to `target`. The
/// melt quote comes first, so a refusal there leaves the token untouched;
/// a failure after the proofs are received hands them back as a new token.
async fn spend_for_hashrate(
    s: &CheckoutState,
    wallet: &Wallet,
    checked: CheckedToken,
    target: &RedeemTarget,
    blanks: Option<Vec<cdk::nuts::BlindedMessage>>,
    stop_hash: Option<String>,
) -> Response {
    match open_redemption(s, wallet, checked, target, blanks, stop_hash).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

/// [`spend_for_hashrate`], answering with the opened order as JSON
/// (`redemption_id`, `amount_tih`, `status_url`, `order_id`, `order_path`).
pub(crate) async fn open_redemption(
    s: &CheckoutState,
    wallet: &Wallet,
    checked: CheckedToken,
    target: &RedeemTarget,
    blanks: Option<Vec<cdk::nuts::BlindedMessage>>,
    stop_hash: Option<String>,
) -> Result<Value, Response> {
    let amount = checked.unspent_tih;
    let pool_url = &target.pool_url;
    let mut request = json!({
        "pool_url": pool_url,
        "worker_name": target.worker,
        "amount_tih": amount,
        "nonce": hex::encode(rand::random::<[u8; 8]>()),
    });
    if let Some(pw) = &target.password {
        request["worker_password"] = json!(pw);
    }
    if !target.fallbacks.is_empty() {
        request["fallback_pools"] = json!(target.fallbacks);
    }
    let request = request.to_string();
    let rid = redemption_id_for(&request);
    // Quote first: it needs no proofs, and a refusal here leaves the token
    // untouched.
    let quote = match wallet
        .melt_quote(PaymentMethod::Custom(HASHRATE.into()), request, None, None)
        .await
    {
        Ok(q) => q,
        Err(e) => {
            return Err(err(
                StatusCode::BAD_GATEWAY,
                format!("redeem quote failed: {e}"),
            ))
        }
    };
    let quote_id = match cdk::mint::QuoteId::from_str(&quote.id) {
        Ok(q) => q,
        Err(e) => return Err(err(StatusCode::INTERNAL_SERVER_ERROR, e)),
    };
    // Melt the token's unspent proofs as they are, with the redeemer's
    // blanks. Nothing passes through a server-side wallet, so the server
    // never holds the redeemer's TiH or the keys to its change, and a
    // refused melt leaves the token spendable.
    let with_change = blanks.is_some();
    let melt = cdk::nuts::MeltRequest::new(quote_id, checked.unspent, blanks);
    if let Err(e) = s.mint.melt(&melt).await {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!(
                "redeem failed: {e}. If your wallet already spent this token, send a fresh one"
            ),
        ));
    }
    let order_id = new_order_id();
    s.orders.insert(Order {
        order_id: order_id.clone(),
        redemption_id: rid,
        quote_id: quote.id.clone(),
        created_ms: now_ms(),
        with_change,
        finalized: false,
        stop_hash,
    });
    tracing::info!(redemption = %rid, amount_tih = amount, %pool_url, with_change, "checkout redemption opened");
    Ok(json!({
        "redemption_id": rid.to_string(),
        "amount_tih": amount,
        "status_url": format!("/checkout/api/redemption/{rid}"),
        "order_id": order_id,
        "order_path": format!("/checkout/order/{order_id}"),
    }))
}

/// Why a pasted token can't be redeemed. `code` is stable for the page;
/// `message` is shown to the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenIssue {
    Empty,
    NotToken,
    NotTih,
    WrongMint,
    Spent,
    Pending,
}

impl TokenIssue {
    fn code(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::NotToken => "not_token",
            Self::NotTih => "not_tih",
            Self::WrongMint => "wrong_mint",
            Self::Spent => "spent",
            Self::Pending => "pending",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Empty => "Paste or scan a Cashu token.",
            Self::NotToken => "That isn't a Cashu token. Copy the cashuB… text from your wallet's send screen, or paste the voucher's words in full.",
            Self::NotTih => "This token isn't TiH, so it can't be redeemed for hashrate here.",
            Self::WrongMint => "This token is from a different mint.",
            Self::Spent => "This token is already spent. If your wallet claimed it, send a fresh token from the wallet.",
            Self::Pending => "This token is in the middle of another redemption. Try again in a moment.",
        }
    }
}

#[derive(Debug)]
pub(crate) struct TokenProblem {
    issue: TokenIssue,
    detail: Option<String>,
}

impl TokenProblem {
    fn new(issue: TokenIssue) -> Self {
        Self {
            issue,
            detail: None,
        }
    }
}

impl IntoResponse for TokenProblem {
    fn into_response(self) -> Response {
        let error = match &self.detail {
            Some(d) => format!("{} ({d})", self.issue.message()),
            None => self.issue.message().to_string(),
        };
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": error, "code": self.issue.code() })),
        )
            .into_response()
    }
}

/// A token checked against the mint without spending it.
pub(crate) struct CheckedToken {
    pub total_tih: u64,
    pub unspent_tih: u64,
    pub unspent: cdk::nuts::Proofs,
    pub memo: Option<String>,
    /// Set when the token was pasted as words: how many parity repaired.
    pub repaired_words: Option<usize>,
    /// The mint identity key the words carried (hex), if any.
    pub mint_key: Option<String>,
}

/// Parse a pasted token and ask the mint (NUT-07) which of its proofs are
/// still unspent. Nothing is spent. Errors other than a bad token (the mint
/// unreachable) come back as `Err` with a 502.
pub(crate) async fn inspect_token(wallet: &Wallet, raw: &str) -> Result<CheckedToken, Response> {
    let problem = |i| Err(TokenProblem::new(i).into_response());
    if raw.trim().is_empty() {
        return problem(TokenIssue::Empty);
    }
    // A pasted token, or the same token as Glossia words.
    let (text, repaired_words, mint_key) = match extract_token(raw) {
        Some(t) => (t, None, None),
        None => match crate::words::from_words(raw) {
            Some(w) => (w.token, Some(w.repaired), w.mint_key.map(hex::encode)),
            None => return problem(TokenIssue::NotToken),
        },
    };
    let token = match Token::from_str(&text) {
        Ok(t) => t,
        Err(_) => return problem(TokenIssue::NotToken),
    };
    if !token.unit().as_ref().is_some_and(is_tih) {
        return problem(TokenIssue::NotTih);
    }
    // The token names the mint's public URL; resolve its proofs against our
    // keysets over loopback. Every keyset, not just the active ones, so a
    // token from before a rotation works.
    let keysets = all_keysets(wallet)
        .await
        .map_err(|e| err(StatusCode::BAD_GATEWAY, e))?;
    let Ok(proofs) = token.proofs(&keysets) else {
        return problem(TokenIssue::WrongMint);
    };
    let states = wallet
        .check_proofs_spent(proofs.clone())
        .await
        .map_err(|e| err(StatusCode::BAD_GATEWAY, format!("mint check failed: {e}")))?;
    let total_tih: u64 = proofs.iter().map(|p| u64::from(p.amount)).sum();
    let mut pending = false;
    let unspent: cdk::nuts::Proofs = proofs
        .into_iter()
        .zip(states)
        .filter(|(_, st)| {
            pending |= matches!(st.state, ProofSpentState::Pending);
            matches!(st.state, ProofSpentState::Unspent)
        })
        .map(|(p, _)| p)
        .collect();
    let unspent_tih = unspent.iter().map(|p| u64::from(p.amount)).sum();
    if unspent_tih == 0 {
        return problem(if pending {
            TokenIssue::Pending
        } else {
            TokenIssue::Spent
        });
    }
    Ok(CheckedToken {
        total_tih,
        unspent_tih,
        unspent,
        memo: token.memo().clone(),
        repaired_words,
        mint_key,
    })
}

/// `POST /checkout/api/token` `{ token }`: what a pasted token is worth
/// here, checked with the mint but not spent.
pub(crate) async fn check_token(State(s): State<Arc<CheckoutState>>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap_or_default();
    let wallet = match fresh_wallet(&s.internal_url).await {
        Ok(w) => w,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let c = match inspect_token(&wallet, v["token"].as_str().unwrap_or_default()).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let below_min = c.unspent_tih < s.min_redeem_tih;
    Json(json!({
        "amount_tih": c.unspent_tih,
        "total_tih": c.total_tih,
        "spent_tih": c.total_tih - c.unspent_tih,
        "memo": c.memo,
        "min_redeem_tih": s.min_redeem_tih,
        "redeemable": !below_min,
        "from_words": c.repaired_words.is_some(),
        "repaired_words": c.repaired_words,
        "mint_key": c.mint_key,
    }))
    .into_response()
}

/// Pull a Cashu token out of whatever was pasted or scanned: a bare
/// `cashuB…`, a `cashu:` URI, a wallet link such as Cashu.me's
/// `…#token=cashuB…`, or a token broken over several lines.
pub(crate) fn extract_token(input: &str) -> Option<String> {
    let s: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    let start = ["cashuB", "cashuA"]
        .iter()
        .filter_map(|p| s.find(p))
        .min()?;
    // Tokens are base64url (V4) or base64 (V3): stop at the first other
    // character, such as a link's `&` or a trailing quote.
    let token: String = s[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '/' | '='))
        .collect();
    (token.len() > 6).then_some(token)
}

fn is_tih(unit: &CurrencyUnit) -> bool {
    matches!(unit, CurrencyUnit::Custom(u) if u.eq_ignore_ascii_case("tih"))
}

/// Mint `amount_tih` of test TiH without a payment, for the operator to
/// rehearse a redemption on a live mint. It opens a mint quote on the first
/// rail and marks it paid from inside the mint, so cdk's books stay
/// consistent: the TiH counts as issued ecash like any other.
pub(crate) async fn operator_test_mint(
    s: &CheckoutState,
    mint: &cdk::mint::Mint,
    amount_tih: u64,
    memo: &str,
) -> Result<(String, String), (StatusCode, String)> {
    let (proofs, quote_id) = operator_mint_proofs(s, mint, amount_tih).await?;
    let mint_url = MintUrl::from_str(&s.public_url)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let token = Token::new(
        mint_url,
        proofs,
        Some(memo.into()),
        CurrencyUnit::Custom("tih".into()),
    );
    Ok((token.to_string(), quote_id))
}

/// The proofs behind [`operator_test_mint`], and the quote id.
pub(crate) async fn operator_mint_proofs(
    s: &CheckoutState,
    mint: &cdk::mint::Mint,
    amount_tih: u64,
) -> Result<(cdk::nuts::Proofs, String), (StatusCode, String)> {
    let bad_gw = |e: String| (StatusCode::BAD_GATEWAY, e);
    let Some(method) = s.methods.first().cloned() else {
        return Err((
            StatusCode::CONFLICT,
            "no payment rail is enabled, so there is no quote to mark paid".into(),
        ));
    };
    let wallet = fresh_wallet(&s.internal_url)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // A pause makes the pricers refuse quotes; a test mint should work
    // even while public sales are paused.
    let paused = s.controls.issuance_paused();
    if paused {
        s.controls.set_issuance_paused(false);
    }
    let quote = new_quote(s, &wallet, &method, amount_tih).await;
    if paused {
        s.controls.set_issuance_paused(true);
    }
    let (quote_id, _) = quote.map_err(|e| bad_gw(format!("mint refused the quote: {e}")))?;
    let (proofs, payment_id) = mint_marked_paid(
        s,
        mint,
        &wallet,
        &method,
        &quote_id,
        amount_tih,
        "operator-test-",
    )
    .await?;
    tracing::warn!(
        amount_tih,
        quote = %quote_id,
        %payment_id,
        "operator minted test TiH without payment"
    );
    Ok((proofs, quote_id))
}

/// Mark `quote_id` (made by `wallet` over `method`) paid from inside the
/// mint with a payment id starting `payment_prefix`, and mint its
/// `amount_tih` TiH. The proofs and the payment id.
pub(crate) async fn mint_marked_paid(
    s: &CheckoutState,
    mint: &cdk::mint::Mint,
    wallet: &Wallet,
    method: &str,
    quote_id: &str,
    amount_tih: u64,
    payment_prefix: &str,
) -> Result<(cdk::nuts::Proofs, String), (StatusCode, String)> {
    let bad_gw = |e: String| (StatusCode::BAD_GATEWAY, e);
    let payment_id = mark_paid(mint, quote_id, amount_tih, payment_prefix).await?;
    let proofs = if method == "bolt11" {
        wallet
            .mint(quote_id, fewest_proofs(amount_tih), None)
            .await
            .map_err(|e| e.to_string())
    } else {
        mint_in_process(s, quote_id, amount_tih)
            .await
            .map_err(|e| e.to_string())
    }
    .map_err(|e| bad_gw(format!("minting failed: {e}")))?;
    let minted: u64 = proofs.iter().map(|p| u64::from(p.amount)).sum();
    if minted != amount_tih {
        return Err(bad_gw(format!(
            "minted {minted} TiH, expected {amount_tih}"
        )));
    }
    Ok((proofs, payment_id))
}

/// Mark mint quote `quote_id` paid from inside the mint, with a payment id
/// of `prefix` and random hex (`operator-test-` for an operator test
/// payment). The payment id.
async fn mark_paid(
    mint: &cdk::mint::Mint,
    quote_id: &str,
    amount_tih: u64,
    prefix: &str,
) -> Result<String, (StatusCode, String)> {
    let bad_gw = |e: String| (StatusCode::BAD_GATEWAY, e);
    let lookup = mint
        .mint_quotes()
        .await
        .map_err(|e| bad_gw(e.to_string()))?
        .into_iter()
        .find(|q| q.id.to_string() == quote_id)
        .map(|q| q.request_lookup_id)
        .ok_or_else(|| bad_gw("quote not found in the mint".into()))?;
    let payment_id = format!("{prefix}{}", hex::encode(rand::random::<[u8; 8]>()));
    mint.pay_mint_quote_for_request_id(cdk::cdk_payment::WaitPaymentResponse {
        payment_identifier: lookup,
        payment_amount: cdk::Amount::new(amount_tih, hashu_mint::payment::tih_unit()),
        payment_id: payment_id.clone(),
    })
    .await
    .map_err(|e| bad_gw(format!("marking the quote paid failed: {e}")))?;

    Ok(payment_id)
}

/// Like [`operator_mint_proofs`], dated to future epoch `epoch` (#126):
/// checked against that epoch's capacity instead of the live stock,
/// reserved there like a future-epoch purchase (so it is owed in that
/// epoch, not now) and signed with the epoch's key. The proofs carry that
/// epoch's keyset: wallets can't spend them until it starts, except in a
/// swap that stays inside the epoch (Hashu's wallet).
pub(crate) async fn operator_mint_future_proofs(
    s: &CheckoutState,
    mint: &cdk::mint::Mint,
    epochs: &hashu_mint::epoch::Epochs,
    epoch: u64,
    amount_tih: u64,
) -> Result<(cdk::nuts::Proofs, String), (StatusCode, String)> {
    use cdk::nuts::PreMintSecrets;
    let bad_gw = |e: String| (StatusCode::BAD_GATEWAY, e);
    let Some(method) = s.methods.first().cloned() else {
        return Err((
            StatusCode::CONFLICT,
            "no payment rail is enabled, so there is no quote to mark paid".into(),
        ));
    };
    epochs
        .reserve_check(epoch, amount_tih)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    let keyset = epochs.keys_for(epoch).ok_or((
        StatusCode::CONFLICT,
        "epochs are not anchored yet".to_string(),
    ))?;
    let paused = s.controls.issuance_paused();
    if paused {
        s.controls.set_issuance_paused(false);
    }
    let quote = crate::epochs::new_future_quote(
        mint,
        &method,
        json!({ "amount": amount_tih, "unit": "tih" }),
    )
    .await;
    if paused {
        s.controls.set_issuance_paused(true);
    }
    let (quote_id, expiry, _) =
        quote.map_err(|e| bad_gw(format!("mint refused the quote: {e}")))?;
    let purchase = epochs
        .reserve_purchase(&quote_id, epoch, amount_tih, expiry)
        .map_err(|e| (StatusCode::CONFLICT, e))?;
    let issued = async {
        let payment_id = mark_paid(mint, &quote_id, amount_tih, "operator-test-").await?;
        let amounts: Vec<u64> = keyset.keys.iter().map(|(a, _)| u64::from(*a)).collect();
        let premint = PreMintSecrets::random(
            keyset.id,
            Amount::from(amount_tih),
            &fewest_proofs(amount_tih),
            &(0u64, amounts).into(),
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let sigs = crate::epochs::issue_purchase(
            epochs,
            mint,
            &quote_id,
            &purchase,
            &premint.blinded_messages(),
        )
        .await?;
        let proofs =
            cdk::dhke::construct_proofs(sigs, premint.rs(), premint.secrets(), &keyset.keys)
                .map_err(|e| bad_gw(format!("minting failed: {e}")))?;
        Ok::<_, (StatusCode, String)>((proofs, payment_id))
    }
    .await;
    let (proofs, payment_id) = match issued {
        Ok(v) => v,
        Err(e) => {
            // Nothing was handed out: free the epoch's room again.
            epochs.drop_purchase(&quote_id);
            return Err(e);
        }
    };
    tracing::warn!(
        amount_tih,
        epoch,
        quote = %quote_id,
        %payment_id,
        "operator minted future-epoch TiH without payment"
    );
    Ok((proofs, quote_id))
}

async fn redemption(State(s): State<Arc<CheckoutState>>, Path(id): Path<String>) -> Response {
    let Some(rid) = parse_id(&id) else {
        return err(StatusCode::BAD_REQUEST, "bad redemption id");
    };
    match redemption_json(&s, &rid) {
        Some(v) => ([(header::CACHE_CONTROL, "no-store")], Json(v)).into_response(),
        None => err(StatusCode::NOT_FOUND, "unknown redemption"),
    }
}

/// Most shares one `shares` call returns.
pub const SHARES_PAGE_MAX: usize = 1000;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct SharesQuery {
    /// First share (by `seq`) to return.
    pub from: u64,
    /// At most this many; 0 or above [`SHARES_PAGE_MAX`] means the max.
    pub limit: usize,
}

/// `GET /checkout/api/redemption/{id}/shares?from=n&limit=m`: the shares
/// credited to a redemption from `from` on, in credit order, with the root
/// and leaf count of its whole share tree at the same moment.
///
/// Each share is the 80-byte block header the rig hashed, the compact
/// share target it was credited against, its ntime and seq: the leaf
/// fields of [`hashu_core::share::ShareLeaf`]. Nothing names a pool or
/// worker (the progress route already shows those to whoever has the id).
/// A wallet that pages to `leaf_count` can rebuild `root` itself
/// (RFC 6962 split, `SHA256(left || right)` inner nodes) and check every
/// header meets its target. The mint keeps no balance for this: it is the
/// share audit journal it already writes.
async fn shares(
    State(s): State<Arc<CheckoutState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<SharesQuery>,
) -> Response {
    let Some(rid) = parse_id(&id) else {
        return err(StatusCode::BAD_REQUEST, "bad redemption id");
    };
    let Some(audit) = s.audit.as_ref() else {
        return err(StatusCode::NOT_FOUND, "this mine keeps no share record");
    };
    if s.ledger.get(&rid).is_none() {
        return err(StatusCode::NOT_FOUND, "unknown redemption");
    }
    let limit = match q.limit {
        0 => SHARES_PAGE_MAX,
        n => n.min(SHARES_PAGE_MAX),
    };
    let page = audit.page(&rid, q.from, limit);
    let next = q.from.saturating_add(page.leaves.len() as u64);
    let shares: Vec<Value> = page
        .leaves
        .iter()
        .zip(&page.info)
        .map(|(l, i)| share_json(l, i))
        .collect();
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "id": id,
            "from": q.from,
            "next": next,
            "leaf_count": page.leaf_count,
            "more": next < page.leaf_count,
            "root": page.root.map(hex::encode),
            "shares": shares,
        })),
    )
        .into_response()
}

/// One credited share as the shares routes send it: the leaf fields, when
/// it was credited and the redemption's delivered TiH right after it (both
/// null for shares journaled before the mine recorded them).
pub(crate) fn share_json(
    l: &hashu_core::share::ShareLeaf,
    i: &hashu_proxy::audit::LeafInfo,
) -> Value {
    json!({
        "seq": l.seq,
        "header": hex::encode(&l.preimage),
        "target_bits": l.target_bits,
        "ntime": l.ntime,
        "sent_ms": i.sent_ms,
        "rig_hashrate_hs": i.rig_hashrate_hs,
        "credited_ms": i.credited_ms,
        "filled_tih": i.filled_hashes.map(|h| h as f64 / HASHES_PER_TIH as f64),
    })
}

/// One rejected share as the routes send it.
pub(crate) fn rejected_json(r: &hashu_proxy::audit::RejectedShare) -> Value {
    json!({
        "seq": r.seq,
        "header": (!r.header.is_empty()).then(|| hex::encode(&r.header)),
        "target_bits": r.target_bits,
        "ntime": r.ntime,
        "at_ms": r.at_ms,
        "reason": r.reason,
    })
}

/// `GET /checkout/api/redemption/{id}/shares/rejected?from=n&limit=m`: the
/// shares the pool refused for a redemption, in the order they came, with
/// the pool's reason. They were never credited and are in no tree; the
/// header is null when the proxy no longer knew the share's job.
async fn rejected_shares(
    State(s): State<Arc<CheckoutState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<SharesQuery>,
) -> Response {
    let Some(rid) = parse_id(&id) else {
        return err(StatusCode::BAD_REQUEST, "bad redemption id");
    };
    let Some(audit) = s.audit.as_ref() else {
        return err(StatusCode::NOT_FOUND, "this mine keeps no share record");
    };
    if s.ledger.get(&rid).is_none() {
        return err(StatusCode::NOT_FOUND, "unknown redemption");
    }
    let limit = match q.limit {
        0 => SHARES_PAGE_MAX,
        n => n.min(SHARES_PAGE_MAX),
    };
    let page = audit.rejected_page(&rid, q.from, limit);
    let next = q.from.saturating_add(page.shares.len() as u64);
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "id": id,
            "from": q.from,
            "next": next,
            "count": page.count,
            "more": next < page.count,
            "shares": page.shares.iter().map(rejected_json).collect::<Vec<_>>(),
        })),
    )
        .into_response()
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// `GET /checkout/api/order/{order_id}`: the redemption's progress, plus
/// its change once it has ended. Viewing the order is also what makes the
/// mint finalize the melt and sign the change.
async fn order(State(s): State<Arc<CheckoutState>>, Path(order_id): Path<String>) -> Response {
    let Some(o) = is_order_id(&order_id)
        .then(|| s.orders.get(&order_id))
        .flatten()
    else {
        return err(StatusCode::NOT_FOUND, "unknown order");
    };
    let Some(mut redemption) = redemption_json(&s, &o.redemption_id) else {
        // The mint opens the redemption in the background of an async
        // melt, so a fresh order can briefly have none yet.
        return (
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({
                "id": o.redemption_id.to_string(),
                "order_id": order_id,
                "state": "opening",
                "can_stop": o.stop_hash.is_some(),
                "change": { "state": "open" },
            })),
        )
            .into_response();
    };
    let change = match change_state(&s, &o).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(order = %order_id, error = %e, "finalizing the melt failed; will retry");
            Change::Waiting
        }
    };
    let change = match change {
        Change::Open => json!({ "state": "open" }),
        Change::Waiting => json!({ "state": "waiting" }),
        Change::None => json!({ "state": "none", "tih": 0 }),
        Change::Unclaimable { tih } => json!({ "state": "unclaimable", "tih": tih }),
        Change::Ready { tih } => json!({
            "state": "ready",
            "tih": tih,
            "mint_url": s.public_url,
            "unit": "tih",
        }),
    };
    redemption["order_id"] = json!(order_id);
    redemption["can_stop"] = json!(o.stop_hash.is_some());
    redemption["rigs_down_since_ms"] = json!(s
        .ledger
        .get(&o.redemption_id)
        .and_then(|r| s.rigs_down_since(&r)));
    redemption["change"] = change;
    ([(header::CACHE_CONTROL, "no-store")], Json(redemption)).into_response()
}

/// `POST /checkout/api/order/{order_id}/stop` with `{ "stop_secret": hex }`:
/// the redeemer stops the redemption now. It settles like the operator's
/// settle: charged for the work delivered (rounded up to whole TiH, never
/// below the floor), and the rest comes back as change on the redeemer's
/// blanks. Only the holder of the secret behind the order's `stop_hash`
/// can stop it; then this answers like `GET` on the order.
async fn stop_order(
    State(s): State<Arc<CheckoutState>>,
    Path(order_id): Path<String>,
    body: Bytes,
) -> Response {
    let Some(o) = is_order_id(&order_id)
        .then(|| s.orders.get(&order_id))
        .flatten()
    else {
        return err(StatusCode::NOT_FOUND, "unknown order");
    };
    let Some(want) = &o.stop_hash else {
        return err(
            StatusCode::FORBIDDEN,
            "this redemption was opened without a stop key, so only the operator can stop it",
        );
    };
    let secret = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v["stop_secret"].as_str().and_then(|h| hex::decode(h).ok()));
    let Some(secret) = secret else {
        return err(StatusCode::BAD_REQUEST, "stop_secret (hex) is required");
    };
    if !hashu_core::redemption::stop_hash_matches(want, &secret) {
        return err(StatusCode::FORBIDDEN, "wrong stop key for this order");
    }
    // A stop that returns nothing only burns the rest of the token (#83):
    // nothing delivered yet on a redemption of its floor, or the remainder
    // already rounds up to the full amount. The operator's settle can still
    // clear such a redemption.
    if let Some(r) = s.ledger.get(&o.redemption_id) {
        let down = s.stop_waived(&r);
        if let Some(why) = stop_refusal(&r, down) {
            return err(StatusCode::CONFLICT, why);
        }
    }
    match s.ledger.settle(&o.redemption_id) {
        Ok(out) => {
            if out.newly_settled {
                tracing::info!(order = %order_id, redemption = %o.redemption_id, change_tih = out.change_tih, "redeemer stopped the redemption");
            }
        }
        // The async melt hasn't opened it yet.
        Err(_) => {
            return err(
                StatusCode::CONFLICT,
                "the redemption is still opening; try again in a moment",
            )
        }
    }
    order(State(s), Path(order_id)).await
}

/// `POST /checkout/api/redemption/{id}/{stop|pause|resume}` with
/// `{ "stop_secret": hex }`: the redeemer's controls for a redemption a
/// wallet opened by melting with `stop_hash` in its request.
///
/// - `stop` settles it like [`stop_order`]: charged for the work delivered
///   (never below the floor), the rest returned as change on the wallet's
///   blanks when it next checks the melt. Same rules as the checkout's
///   stop ([`stop_refusal`]).
/// - `pool` with `pool_url`, `worker_name`, optional `worker_password`
///   and optional `fallback_pools` sends its hashrate there from now on
///   (any time, paused or not, before the floor too: it changes nothing
///   charged). The router switches its rigs in place.
/// - `pause` sends its hashrate elsewhere until `resume`. Nothing is
///   charged or returned; it keeps its place and stays owed. The redeemer
///   can't resume a pause the operator set (409); while the operator has
///   it paused the redeemer may stop it before the floor, like downtime.
///
/// Answers like `GET /checkout/api/redemption/{id}`.
async fn redeemer_action(
    State(s): State<Arc<CheckoutState>>,
    Path((id, action)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let Some(rid) = parse_id(&id) else {
        return err(StatusCode::BAD_REQUEST, "bad redemption id");
    };
    if !matches!(action.as_str(), "stop" | "pause" | "resume" | "pool") {
        return err(StatusCode::NOT_FOUND, "unknown action");
    }
    let Some(r) = s.ledger.get(&rid) else {
        return err(StatusCode::NOT_FOUND, "unknown redemption");
    };
    if r.stop_hash.is_none() {
        return err(
            StatusCode::FORBIDDEN,
            "this redemption was opened without a stop key, so only the operator can stop it",
        );
    }
    let v = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    let secret = v["stop_secret"].as_str().and_then(|h| hex::decode(h).ok());
    let Some(secret) = secret else {
        return err(StatusCode::BAD_REQUEST, "stop_secret (hex) is required");
    };
    if !r.stop_key_matches(&secret) {
        return err(StatusCode::FORBIDDEN, "wrong stop key for this redemption");
    }
    if r.is_finished() {
        return err(StatusCode::CONFLICT, "this redemption has already ended");
    }
    match action.as_str() {
        "stop" => {
            let down = s.stop_waived(&r);
            if let Some(why) = stop_refusal(&r, down) {
                return err(StatusCode::CONFLICT, why);
            }
            if let Ok(out) = s.ledger.settle(&rid) {
                if out.newly_settled {
                    tracing::info!(redemption = %rid, change_tih = out.change_tih, "redeemer stopped the redemption");
                }
            }
        }
        "pause" => {
            let _ = s.ledger.pause(&rid, Pauser::Redeemer);
        }
        "pool" => {
            let (primary, fallbacks) =
                match new_pools(&v, &r, s.encrypted_pools_only, &s.redeem_pools) {
                    Ok(p) => p,
                    Err(why) => return err(StatusCode::BAD_REQUEST, why),
                };
            let _ = s.ledger.change_pools(&rid, primary, fallbacks);
        }
        _ => {
            if let Err(e) = s.ledger.resume(&rid, Pauser::Redeemer) {
                return err(StatusCode::CONFLICT, e);
            }
        }
    }
    match redemption_json(&s, &rid) {
        Some(v) => ([(header::CACHE_CONTROL, "no-store")], Json(v)).into_response(),
        None => err(StatusCode::NOT_FOUND, "unknown redemption"),
    }
}

/// The pools a `pool` action asks for: `pool_url`, `worker_name`,
/// optional `worker_password`, and optional `fallback_pools` (left as they
/// were when absent). Same checks as a melt request.
fn new_pools(
    v: &Value,
    r: &hashu_core::redemption::Redemption,
    encrypted_only: bool,
    allowed: &hashu_mint::pool_allowlist::PoolAllowlist,
) -> Result<
    (
        hashu_core::redemption::PoolTarget,
        Vec<hashu_core::redemption::PoolTarget>,
    ),
    String,
> {
    use hashu_core::redemption::{PoolTarget, MAX_FALLBACK_POOLS};
    use hashu_mint::melt::{is_encrypted_pool_url, is_routable_pool_url, unencrypted_refusal};
    let primary = PoolTarget {
        pool_url: v["pool_url"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string(),
        worker_name: v["worker_name"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string(),
        worker_password: v["worker_password"].as_str().map(str::to_string),
    };
    let fallbacks: Vec<PoolTarget> = match v.get("fallback_pools") {
        None | Some(Value::Null) => r.fallbacks.clone(),
        Some(f) => {
            serde_json::from_value(f.clone()).map_err(|e| format!("invalid fallback_pools: {e}"))?
        }
    };
    if fallbacks.len() > MAX_FALLBACK_POOLS {
        return Err(format!("at most {MAX_FALLBACK_POOLS} fallback_pools"));
    }
    for (i, p) in std::iter::once(&primary).chain(&fallbacks).enumerate() {
        let what = if i == 0 {
            "pool_url".to_string()
        } else {
            format!("fallback_pools[{}].pool_url", i - 1)
        };
        if !is_routable_pool_url(&p.pool_url) {
            return Err(format!("{what} must be stratum+tcp://host:port, stratum+ssl://host:port or stratum2+tcp://host[:port]/<authority key>"));
        }
        if !allowed.allows(&p.pool_url) {
            return Err(hashu_mint::pool_allowlist::unlisted_refusal(&p.pool_url));
        }
        if encrypted_only && !is_encrypted_pool_url(&p.pool_url) {
            return Err(unencrypted_refusal(&p.pool_url));
        }
        if p.worker_name.is_empty() {
            return Err(format!("a worker name is required for {what}"));
        }
    }
    Ok((primary, fallbacks))
}

/// Why the redeemer may not stop `r` now, if they may not. `down`: the
/// rigs filling it are down (see `hashu_core::availability`).
fn stop_refusal(r: &hashu_core::redemption::Redemption, down: bool) -> Option<String> {
    // Below the floor a stop charges the whole floor for less work, so
    // only the operator may end the redemption there (e.g. a delivery that
    // never started). While the rigs are down the redeemer may: nothing is
    // being delivered, so waiting gains them nothing.
    if !down && !r.is_finished() && r.accumulated_hashes < u128::from(r.floor_tih) * HASHES_PER_TIH
    {
        return Some(format!("the redeemer can stop this redemption once {} TiH is delivered; before that only the mine operator can stop it", r.floor_tih));
    }
    if let Some((charged, 0)) = r.settle_preview() {
        return Some(format!("stopping now would charge all {charged} TiH and return nothing, so this redemption cannot be stopped for change"));
    }
    None
}

/// Where an order's change stands. The server only reports it: the change
/// is signed on the redeemer's blanks, and the order page restores and
/// unblinds it in the browser (NUT-09) with a key the server never sees.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    /// The redemption is still running.
    Open,
    /// It ended, but the mint hasn't signed the change yet.
    Waiting,
    /// It ended with nothing to return.
    None,
    /// `tih` came back, signed on the redeemer's blanks.
    Ready { tih: u64 },
    /// `tih` was undelivered, but the redemption sent no blanks to sign it on.
    Unclaimable { tih: u64 },
}

/// Make sure the mint has finalized the order's melt (so the change is
/// signed), and say what came back.
async fn change_state(s: &CheckoutState, o: &Order) -> anyhow::Result<Change> {
    let Some(r) = s.ledger.get(&o.redemption_id) else {
        return Ok(Change::Waiting);
    };
    if !r.is_finished() {
        return Ok(Change::Open);
    }
    if !o.finalized {
        // cdk finalizes a pending melt while checking it, but answers with
        // the state it read first: the second check reports the outcome.
        let quote = cdk::mint::QuoteId::from_str(&o.quote_id)?;
        let mut state = cdk::nuts::MeltQuoteState::Unknown;
        for _ in 0..2 {
            state = s.mint.check_melt_quote(&quote).await?.state();
            if state == cdk::nuts::MeltQuoteState::Paid {
                break;
            }
        }
        if state != cdk::nuts::MeltQuoteState::Paid {
            return Ok(Change::Waiting);
        }
        s.orders.set_finalized(&o.order_id);
    }
    Ok(match r.change_tih() {
        0 => Change::None,
        tih if o.with_change => Change::Ready { tih },
        tih => Change::Unclaimable { tih },
    })
}

/// Summed hashrate of `rigs` (label, rate); `None` while none has a rate.
fn rigs_hashrate(rigs: &[(String, Option<f64>)]) -> Option<f64> {
    rigs.iter().filter_map(|(_, hs)| *hs).reduce(|a, b| a + b)
}

/// A redemption's progress for the page, or `None` if unknown.
fn redemption_json(s: &CheckoutState, rid: &RedemptionId) -> Option<Value> {
    let r = s.ledger.get(rid)?;
    let id = rid.to_string();
    let track = s.meter.tracks().into_iter().find(|t| t.id == id);
    let filled = r.accumulated_hashes as f64 / HASHES_PER_TIH as f64;
    let pools = r.pools();
    // Which pool is getting the hashrate now: 0 = `pool_url`, then the
    // fallbacks in order; null while no rig is on it.
    let serving = s.ledger.serving_pool(rid).filter(|i| *i < pools.len());
    // Rigs on it now and, while it has none, when one should take it.
    let start = (!r.is_finished() && !r.is_paused())
        .then(|| s.router.get())
        .flatten()
        .map(|router| {
            router
                .rig_queue(r.supplier.as_deref())
                .orders
                .remove(rid)
                .unwrap_or_default()
        });
    // The rigs' hashrate on it now (sum of their 5-minute rates, as the
    // operator dashboard shows it); null without a router, while paused or
    // finished, or before any rig on it has a rate.
    let rigs_hashrate_hs = (!r.is_finished() && !r.is_paused())
        .then(|| s.router.get())
        .flatten()
        .and_then(|router| router.rigs_by_redemption().remove(rid))
        .and_then(|rigs| rigs_hashrate(&rigs));
    Some(json!({
            "id": id,
            "pool_url": r.pool_url,
            "worker_name": r.worker_name,
            // Passwords stay out: this route is public.
            "fallback_pools": r.fallbacks.iter().map(|p| json!({
                "pool_url": p.pool_url,
                "worker_name": p.worker_name,
            })).collect::<Vec<_>>(),
            "serving_pool": serving,
            // Whole TiH each pool got, adding up to the delivered total.
            "pool_tih": r.pool_tih().iter().map(|(p, tih)| json!({
                "pool_url": p.pool_url,
                "worker_name": p.worker_name,
                "tih": tih,
            })).collect::<Vec<_>>(),
            "serving_pool_url": serving.map(|i| pools[i].pool_url.clone()),
            // Its worker there, and why the rigs left the pool before it.
            "serving_worker_name": serving.map(|i| pools[i].worker_name.clone()),
            "serving_pool_reason": serving
                .filter(|i| *i > 0)
                .and_then(|_| s.ledger.pool_fault(rid)),
            // Ehash passed on from the mine's key at an ehash pool, for
            // the wallet to fetch from the pool (crate::sweep); else null.
            "ehash_sweep": crate::sweep::installed().and_then(|w| w.json(rid, &s.ledger)),
            "amount_tih": r.amount_tih,
            "floor_tih": r.floor_tih,
            "filled_tih": filled,
            // What a stop right now would charge and return; null once finished.
            "stop_charge_tih": r.settle_preview().map(|(c, _)| c),
            "stop_change_tih": r.settle_preview().map(|(_, m)| m),
            // The wallet that opened it holds a stop key (melt request
            // `stop_hash`): it may stop, pause and resume it.
            "can_stop": r.stop_hash.is_some(),
            "paused": r.is_paused(),
            // "redeemer" or "operator" while paused, else null.
            "paused_by": r.paused_by.map(|p| p.as_str()),
            // When it opened and every pause `{from_ms, to_ms}` (to_ms
            // null while paused), Unix ms; both null when the mine didn't
            // keep the times (opened before it did).
            "opened_ms": r.pause_history().and(r.opened_ms),
            "pauses": r.pause_history(),
            // Rigs filling it now (null once finished, while paused, or
            // without a router), and while 0 the seconds until one should
            // take it (null when there is no estimate).
            "rigs": start.as_ref().map(|o| o.rigs),
            "waiting_for_rig": start.as_ref().is_some_and(|o| o.rigs == 0),
            "start_in_s": start.as_ref().and_then(|o| (o.rigs == 0).then_some(o.start_s).flatten()),
            "rigs_hashrate_hs": rigs_hashrate_hs,
            // Seconds until it should be filled, sharing the rigs with the
            // other open orders as the router does (a new order slows it,
            // a finished one speeds it up); null while paused, finished,
            // or without an estimate.
            "finish_in_s": start.as_ref().and_then(|o| o.finish_s),
            // Why a stop now would be refused; null when it would go
            // through (or the redemption has ended).
            "stop_refusal": (!r.is_finished()).then(|| stop_refusal(&r, s.stop_waived(&r))).flatten(),
            "progress": if r.target_hashes == 0 { 1.0 } else { (r.accumulated_hashes as f64 / r.target_hashes as f64).min(1.0) },
            "state": r.state.as_str(),
            "spent_tih": r.is_finished().then(|| r.spent_tih()),
            "change_tih": r.is_finished().then(|| r.change_tih()),
            "track": track,
            // `{basis, j_per_th, j_per_tih, kwh}` of the work delivered so
            // far, from the efficiency stated for each share's rig; null
            // unless every share's rig had one.
            "delivered_efficiency": delivered_efficiency_json(s, rid, filled),
            "now_ms": now_ms(),
    }))
}

pub(crate) fn parse_id(s: &str) -> Option<RedemptionId> {
    let bytes = hex::decode(s).ok()?;
    let arr: [u8; 16] = bytes.try_into().ok()?;
    Some(RedemptionId::from_bytes(arr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rigs_hashrate_sums_the_rigs_with_a_rate() {
        assert_eq!(rigs_hashrate(&[]), None);
        assert_eq!(rigs_hashrate(&[("a".into(), None)]), None);
        assert_eq!(
            rigs_hashrate(&[
                ("a".into(), Some(9.95e12)),
                ("b".into(), None),
                ("c".into(), Some(5.17e12)),
            ]),
            Some(9.95e12 + 5.17e12)
        );
    }

    #[test]
    fn onchain_address_comes_from_the_bip21_request() {
        assert_eq!(
            onchain_address("bitcoin:bc1qx?amount=0.00010000"),
            Some("bc1qx")
        );
        assert_eq!(onchain_address("bitcoin:bc1qx"), Some("bc1qx"));
        assert_eq!(onchain_address("lnbc1..."), None);
    }

    #[test]
    fn pool_checks_only_dial_public_addresses() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        for a in ["1.1.1.1", "64.23.252.133", "2606:4700::1111"] {
            assert!(is_public_ip(ip(a)), "{a}");
        }
        for a in [
            "127.0.0.1",
            "10.0.0.1",
            "172.17.0.2",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "198.18.0.1",
            "240.0.0.1",
            "192.0.2.1",
            "2001:db8::1",
            "ff02::1",
            "::",
            // IPv4 inside IPv6 is judged as the IPv4 address.
            "::127.0.0.1",
            "::10.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::1",
            "2002:7f00:1::",
            "2002:a00:1::1",
            "fec0::1",
            "100::1",
        ] {
            assert!(!is_public_ip(ip(a)), "{a}");
        }
        for a in ["::1.1.1.1", "64:ff9b::1.1.1.1", "2002:101:101::1"] {
            assert!(is_public_ip(ip(a)), "{a}");
        }
    }

    #[tokio::test]
    async fn pool_check_refuses_the_mints_own_network() {
        assert!(public_pool_host("stratum+tcp://127.0.0.1:3333")
            .await
            .is_err());
        assert!(public_pool_host("stratum+ssl://[::1]:443").await.is_err());
        assert!(public_pool_host("stratum+tcp://localhost:3334")
            .await
            .is_err());
        // Stratum V2 without a port is checked on its default, 3336.
        let e = public_pool_host(
            "stratum2+tcp://127.0.0.1/9bXiEd8boQVhq7WddEcERUL5tyyJVFYdU8th3HfbNXK3Yw6GRXh",
        )
        .await
        .unwrap_err();
        assert_eq!(e, "pool host is not a public address");
        // A name that resolves nowhere is refused, not dialed.
        let e = public_pool_host("stratum+tcp://no-such-pool.invalid:3333")
            .await
            .unwrap_err();
        assert!(e.starts_with("pool host does not resolve"), "{e}");
    }

    #[test]
    fn pool_change_refuses_plain_pools_on_an_encrypted_only_mint() {
        use hashu_core::redemption::Redemption;
        let r = Redemption::new(
            RedemptionId::from_bytes([1; 16]),
            8,
            "stratum+ssl://a:443".into(),
            "w".into(),
        );
        let any = hashu_mint::pool_allowlist::PoolAllowlist::any();
        let plain = json!({"pool_url": "stratum+tcp://b:3333", "worker_name": "w"});
        assert!(new_pools(&plain, &r, false, &any).is_ok());
        assert!(new_pools(&plain, &r, true, &any)
            .unwrap_err()
            .contains("encrypted"));
        let tls = json!({"pool_url": "stratum+ssl://b:443", "worker_name": "w",
            "fallback_pools": [{"pool_url": "stratum+tcp://c:1", "worker_name": "w"}]});
        assert!(new_pools(&tls, &r, true, &any).is_err());
    }

    #[test]
    fn pool_change_refuses_unlisted_pools() {
        use hashu_core::redemption::Redemption;
        use hashu_mint::pool_allowlist::PoolAllowlist;
        let r = Redemption::new(
            RedemptionId::from_bytes([1; 16]),
            8,
            "stratum+tcp://solo.ckpool.org:3333".into(),
            "w".into(),
        );
        let known = PoolAllowlist::parse("known").unwrap();
        let listed = json!({"pool_url": "stratum+ssl://public-pool.io:4333", "worker_name": "w"});
        assert!(new_pools(&listed, &r, false, &known).is_ok());
        let loop_back = json!({"pool_url": "stratum+tcp://mine.hashu.io:3333", "worker_name": "w"});
        assert!(new_pools(&loop_back, &r, false, &known)
            .unwrap_err()
            .contains("doesn't redeem to mine.hashu.io"));
        // An unlisted backup pool is refused too.
        let backup = json!({"pool_url": "stratum+ssl://public-pool.io:4333", "worker_name": "w",
            "fallback_pools": [{"pool_url": "stratum+tcp://mine.hashu.io:3333", "worker_name": "w"}]});
        assert!(new_pools(&backup, &r, false, &known).is_err());
    }

    #[test]
    fn downtime_lets_the_redeemer_stop_before_the_floor() {
        use hashu_core::redemption::Redemption;
        let id = RedemptionId::from_bytes([7; 16]);
        // 4 PiH with a 1 PiH floor, nothing delivered.
        let r =
            Redemption::new(id, 4096, "stratum+tcp://p:3333".into(), "w".into()).with_floor(1024);
        assert!(stop_refusal(&r, false).unwrap().contains("once 1024 TiH"));
        assert_eq!(stop_refusal(&r, true), None);
        assert_eq!(r.settle_preview(), Some((1024, 3072)));
        // Exactly the floor: nothing would come back, down or not.
        let r =
            Redemption::new(id, 1024, "stratum+tcp://p:3333".into(), "w".into()).with_floor(1024);
        assert!(stop_refusal(&r, true).unwrap().contains("return nothing"));
    }

    #[test]
    fn extracts_pasted_tokens() {
        let t = "cashuBo2FteBlodHRwczovL21pbnQ_aGFzaHUuaW8-YXVjdGho";
        assert_eq!(extract_token(t).as_deref(), Some(t));
        assert_eq!(extract_token(&format!("  {t}\n")).as_deref(), Some(t));
        assert_eq!(extract_token(&format!("cashu:{t}")).as_deref(), Some(t));
        assert_eq!(
            extract_token(&format!("web+cashu://{t}")).as_deref(),
            Some(t)
        );
        assert_eq!(
            extract_token(&format!("https://wallet.cashu.me/#token={t}&x=1")).as_deref(),
            Some(t)
        );
        let wrapped = format!("{}\n{}", &t[..20], &t[20..]);
        assert_eq!(extract_token(&wrapped).as_deref(), Some(t));
        assert_eq!(extract_token("hello"), None);
    }

    /// The checkout's pool drop-down mirrors the /redeem/ guides: every
    /// entry links to a guide that exists and still lists that URL.
    #[test]
    fn pool_picker_matches_redeem_guides() {
        let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/redeem");
        let pools = PAGE
            .split("const POOLS = [")
            .nth(1)
            .and_then(|r| r.split("\n]\n").next())
            .expect("POOLS list in checkout.html");
        let mut n = 0;
        for line in pools.lines().filter(|l| l.contains("id: '")) {
            let field = |k: &str| {
                line.split(&format!("{k}: '"))
                    .nth(1)
                    .and_then(|r| r.split('\'').next())
                    .unwrap_or_else(|| panic!("{k} in {line}"))
            };
            let (id, url) = (field("id"), field("url"));
            let guide = std::fs::read_to_string(docs.join(format!("{id}.md")))
                .unwrap_or_else(|e| panic!("docs/redeem/{id}.md: {e}"));
            assert!(
                guide.contains(url),
                "docs/redeem/{id}.md no longer lists {url}"
            );
            n += 1;
        }
        assert!(n >= 5, "only {n} pools parsed");
    }

    /// Rigly Block Party's worker prefix (Rigly's address) is kept in one
    /// constant on the checkout page, and its guide gives the same one.
    #[test]
    fn rigly_prefix_matches_its_guide() {
        let prefix = PAGE
            .split("const RIGLY_PREFIX = '")
            .nth(1)
            .and_then(|r| r.split('\'').next())
            .expect("RIGLY_PREFIX in checkout.html");
        assert_eq!(prefix.len(), 34, "{prefix}");
        assert!(PAGE.contains("prefix: RIGLY_PREFIX"));
        let guide = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../docs/redeem/rigly-block-party.md"),
        )
        .expect("rigly-block-party.md");
        assert!(guide.contains(&format!("`{prefix}.<your BTC payout address>`")));
    }

    /// Wallets on other origins can read the public checkout APIs.
    #[tokio::test]
    async fn public_api_allows_any_origin() {
        use tower::ServiceExt;
        let app = axum::Router::new().route(
            "/x",
            get(|| async { "ok" }).layer(from_fn(allow_any_origin)),
        );
        let req = axum::http::Request::get("/x")
            .header(header::ORIGIN, "https://app.example")
            .body(axum::body::Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    }

    #[test]
    fn tih_unit_any_case() {
        assert!(is_tih(&CurrencyUnit::Custom("tih".into())));
        assert!(is_tih(&CurrencyUnit::Custom("TiH".into())));
        assert!(!is_tih(&CurrencyUnit::Sat));
    }

    /// A whole mint in-process: TiH unit, the `hashrate` melt and a fake
    /// Lightning rail, its API on a loopback port, and the checkout state
    /// the handlers run on.
    mod live {
        use super::super::*;
        use axum::http::HeaderValue;
        use cdk::mint::{MintBuilder, MintMeltLimits, UnitConfig};
        use hashu_mint::lightning::add_lightning_issuance;
        use hashu_mint::melt::HashrateMelter;
        use hashu_mint::payment::{tih_unit, TihIssuer};
        use hashu_mint::pricing::{PricingError, TihPricer};
        use hashu_proxy::ProxyMetrics;

        #[derive(Debug)]
        struct TenSatsPerTih;
        impl TihPricer for TenSatsPerTih {
            fn price(&self, amount_tih: u64) -> Result<u64, PricingError> {
                Ok(amount_tih * 10)
            }
        }

        async fn start() -> Arc<CheckoutState> {
            let ledger = Arc::new(RedemptionLedger::new());
            let db = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
            let mut builder = MintBuilder::new(db.clone());
            builder
                .configure_unit(
                    tih_unit(),
                    UnitConfig {
                        amounts: crate::mint::DENOMS.to_vec(),
                        input_fee_ppk: 0,
                    },
                )
                .unwrap();
            builder
                .add_payment_processor(
                    tih_unit(),
                    PaymentMethod::Custom(HASHRATE.into()),
                    MintMeltLimits::new(1, 1000),
                    // Floor 1 TiH keeps the small test amounts redeemable.
                    Arc::new(HashrateMelter::new(ledger.clone()).with_min_tih(1)),
                )
                .await
                .unwrap();
            // Sell uncapped: there are no rentals in a test.
            let capacity = Arc::new(hashu_mint::capacity::CapacityBook::new());
            capacity.set_limit(Some(false));
            let controls = Arc::new(MintControls::with_capacity(0, capacity));
            let pricer = Arc::new(ControlledPricer::new(
                Arc::new(TenSatsPerTih),
                controls.clone(),
            ));
            let node = cdk_fake_wallet::FakeWallet::new(
                cdk::types::FeeReserve {
                    min_fee_reserve: 1.into(),
                    percent_fee_reserve: 0.0,
                },
                Default::default(),
                Default::default(),
                2,
                CurrencyUnit::Sat,
            );
            let issuer = TihIssuer::new(pricer.clone(), Arc::new(node), CurrencyUnit::Sat);
            builder = add_lightning_issuance(builder, issuer, MintMeltLimits::new(1, 1000))
                .await
                .unwrap();
            let mut info = builder.current_mint_info();
            let hashrate = PaymentMethod::Custom(HASHRATE.into());
            info.nuts.nut04.methods.retain(|m| m.method != hashrate);
            info.nuts.nut05.methods.retain(|m| m.method == hashrate);
            builder = builder.with_mint_info(info);
            let seed: [u8; 64] = std::array::from_fn(|_| rand::random());
            let mint = Arc::new(builder.build_with_seed(db, &seed).await.unwrap());
            mint.start().await.unwrap();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let app = cdk_axum::create_mint_router(
                mint.clone(),
                vec![HASHRATE.to_string(), "bolt11".into()],
            )
            .await
            .unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await });

            let meter = Arc::new(HashrateMeter::new(
                Arc::new(ProxyMetrics::default()),
                ledger.clone(),
                Duration::from_secs(60),
            ));
            Arc::new(CheckoutState::new(
                url.clone(),
                url,
                controls,
                Some(pricer),
                None,
                vec!["bolt11".into()],
                1,
                1000,
                ledger,
                mint,
                meter,
                Arc::new(OrderBook::new()),
            ))
        }

        async fn token(s: &CheckoutState, tih: u64) -> String {
            operator_test_mint(s, &s.mint, tih, "test").await.unwrap().0
        }

        fn body(amount_tih: Option<u64>) -> Bytes {
            let mut v = json!({
                "pool_url": "stratum+tcp://pool.example:3333",
                "worker_name": "alice.rig1",
            });
            if let Some(a) = amount_tih {
                v["amount_tih"] = json!(a);
            }
            Bytes::from(v.to_string())
        }

        fn paying(token: &str) -> HeaderMap {
            let mut h = HeaderMap::new();
            h.insert(paid::X_CASHU, HeaderValue::from_str(token).unwrap());
            h
        }

        async fn call(
            s: &Arc<CheckoutState>,
            h: HeaderMap,
            b: Bytes,
        ) -> (StatusCode, HeaderMap, Value) {
            let r = paid_redeem(State(s.clone()), h, b).await;
            let (parts, body) = r.into_parts();
            let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
            (
                parts.status,
                parts.headers,
                serde_json::from_slice(&bytes).unwrap(),
            )
        }

        async fn unspent(s: &CheckoutState, t: &str) -> u64 {
            let w = fresh_wallet(&s.internal_url).await.unwrap();
            match inspect_token(&w, t).await {
                Ok(c) => c.unspent_tih,
                Err(_) => 0,
            }
        }

        async fn get_shares(
            s: &Arc<CheckoutState>,
            id: &str,
            q: SharesQuery,
        ) -> (StatusCode, Value) {
            let r = shares(
                State(s.clone()),
                Path(id.to_string()),
                axum::extract::Query(q),
            )
            .await;
            let (parts, body) = r.into_parts();
            let bytes = axum::body::to_bytes(body, 1 << 22).await.unwrap();
            (parts.status, serde_json::from_slice(&bytes).unwrap())
        }

        #[tokio::test]
        async fn shares_stream_over_a_websocket() {
            use futures::{SinkExt, StreamExt};
            use hashu_core::redemption::Redemption;
            use tokio_tungstenite::tungstenite::Message as WsMsg;
            let rid = RedemptionId::from_bytes([8; 16]);
            let id = rid.to_string();
            let serve = |s: Arc<CheckoutState>| async move {
                let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = l.local_addr().unwrap();
                tokio::spawn(async move { axum::serve(l, router(s)).await });
                addr
            };
            let status = |addr: std::net::SocketAddr, id: &str| {
                let url = format!("ws://{addr}/checkout/api/redemption/{id}/shares/ws");
                async move {
                    match tokio_tungstenite::connect_async(url).await {
                        Ok(_) => 101,
                        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => r.status().as_u16(),
                        Err(e) => panic!("{e}"),
                    }
                }
            };

            // A mine that keeps no share record.
            let bare = serve(start().await).await;
            assert_eq!(status(bare, &id).await, 404);

            let audit = Arc::new(ShareAudit::new());
            let st = Arc::try_unwrap(start().await)
                .ok()
                .unwrap()
                .with_audit(audit.clone());
            let s = Arc::new(st);
            let addr = serve(s.clone()).await;
            assert_eq!(status(addr, "xyz").await, 400);
            assert_eq!(status(addr, &id).await, 404, "not in the ledger");
            s.ledger
                .open(Redemption::new(
                    rid,
                    8,
                    "stratum+tcp://p:3333".into(),
                    "w".into(),
                ))
                .unwrap();
            // A plain GET is not an upgrade.
            let plain = reqwest::get(format!(
                "http://{addr}/checkout/api/redemption/{id}/shares/ws"
            ))
            .await
            .unwrap();
            assert!(plain.status().is_client_error());

            audit.append(rid, vec![1; 80], 0x1d00_ffff, 1);
            let (mut ws, _) = tokio_tungstenite::connect_async(format!(
                "ws://{addr}/checkout/api/redemption/{id}/shares/ws?from=0"
            ))
            .await
            .unwrap();
            async fn next<S>(ws: &mut S) -> Value
            where
                S: futures::Stream<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>>
                    + Unpin,
            {
                loop {
                    match ws.next().await.unwrap().unwrap() {
                        WsMsg::Text(t) => return serde_json::from_str::<Value>(&t).unwrap(),
                        WsMsg::Close(_) => return Value::Null,
                        _ => {}
                    }
                }
            }
            let page = next(&mut ws).await;
            assert_eq!(page["type"], "shares");
            assert_eq!(page["leaf_count"], 1);
            audit.append(rid, vec![2; 80], 0x1d00_ffff, 2);
            let share = next(&mut ws).await;
            assert_eq!(
                (share["type"].as_str(), share["seq"].as_u64()),
                (Some("share"), Some(1))
            );

            // Full: the next one is turned away until a stream closes.
            let permits = s
                .share_streams
                .clone()
                .acquire_many_owned(s.share_streams.available_permits() as u32)
                .await
                .unwrap();
            assert_eq!(status(addr, &id).await, 503);
            drop(permits);

            // The wallet's messages are ignored; its close ends the stream.
            ws.send(WsMsg::Text("hello".into())).await.unwrap();
            audit.append(rid, vec![3; 80], 0x1d00_ffff, 3);
            assert_eq!(next(&mut ws).await["seq"], 2);
            let before = s.share_streams.available_permits();
            ws.close(None).await.unwrap();
            for _ in 0..100 {
                if s.share_streams.available_permits() > before {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(s.share_streams.available_permits(), before + 1);
        }

        #[tokio::test]
        async fn efficiency_is_null_until_every_rig_is_stated() {
            use hashu_core::redemption::Redemption;
            use hashu_proxy::credit::ConnectionId;
            let s = start().await;
            // No router yet: nothing measured, nothing stated.
            let v = efficiency_json(&s);
            assert_eq!(v["basis"], "operator_stated");
            assert!(v["j_per_th"].is_null());
            assert_eq!(v["rigs"], 0);
            let r = efficiency(State(s.clone())).await;
            assert_eq!(r.status(), StatusCode::OK);
            let Json(info) = info(State(s.clone())).await;
            assert!(info["efficiency"]["j_per_th"].is_null());

            let router = Arc::new(
                hashu_proxy::router::Router::new("pool:3333", s.ledger.clone())
                    .with_efficiency(s.controls.rig_efficiency.clone()),
            );
            let _ = s.router.set(router.clone());
            let rid = RedemptionId::from_bytes([4; 16]);
            s.ledger
                .open(Redemption::new(
                    rid,
                    8,
                    "stratum+tcp://p:3333".into(),
                    "w".into(),
                ))
                .unwrap();
            // A redemption with no share yet, and a share from a rig with
            // no stated efficiency: null, never a guess.
            assert!(redemption_json(&s, &rid).unwrap()["delivered_efficiency"].is_null());
            let a = router.assign_with(ConnectionId::next(), Some(&json!(["hashu.bitaxe", "x"])));
            router.observe_share(a.conn, 1.0, Some(rid));
            assert!(redemption_json(&s, &rid).unwrap()["delivered_efficiency"].is_null());

            // Stated from then on, on a fresh redemption.
            s.controls
                .set_rig_efficiency(&[("hashu.bitaxe".into(), Some(20.0))])
                .unwrap();
            let rid2 = RedemptionId::from_bytes([5; 16]);
            s.ledger
                .open(Redemption::new(
                    rid2,
                    8,
                    "stratum+tcp://p:3333".into(),
                    "w".into(),
                ))
                .unwrap();
            router.observe_share(a.conn, 1024.0, Some(rid2));
            s.ledger.credit_share(&rid2, 1024.0).unwrap();
            let d = redemption_json(&s, &rid2).unwrap()["delivered_efficiency"].clone();
            assert_eq!(d["j_per_th"], 20.0);
            let j_per_tih = 20.0 * HASHES_PER_TIH as f64 / 1e12;
            assert_eq!(d["j_per_tih"], j_per_tih);
            let filled = redemption_json(&s, &rid2).unwrap()["filled_tih"]
                .as_f64()
                .unwrap();
            assert!((d["kwh"].as_f64().unwrap() - j_per_tih * filled / 3.6e6).abs() < 1e-12);
        }

        #[tokio::test]
        async fn rejected_shares_and_credit_times_are_served() {
            use hashu_core::redemption::Redemption;
            let rid = RedemptionId::from_bytes([9; 16]);
            let id = rid.to_string();
            let call = |s: Arc<CheckoutState>, id: String, from: u64, limit: usize| async move {
                let r = rejected_shares(
                    State(s),
                    Path(id),
                    axum::extract::Query(SharesQuery { from, limit }),
                )
                .await;
                let (parts, body) = r.into_parts();
                let bytes = axum::body::to_bytes(body, 1 << 22).await.unwrap();
                (
                    parts.status,
                    serde_json::from_slice::<Value>(&bytes).unwrap(),
                )
            };
            let bare = start().await;
            assert_eq!(call(bare, id.clone(), 0, 0).await.0, StatusCode::NOT_FOUND);
            let audit = Arc::new(ShareAudit::new());
            let s = Arc::new(
                Arc::try_unwrap(start().await)
                    .ok()
                    .unwrap()
                    .with_audit(audit.clone()),
            );
            assert_eq!(
                call(s.clone(), "x".into(), 0, 0).await.0,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(
                call(s.clone(), id.clone(), 0, 0).await.0,
                StatusCode::NOT_FOUND
            );
            s.ledger
                .open(Redemption::new(
                    rid,
                    8,
                    "stratum+tcp://p:3333".into(),
                    "w".into(),
                ))
                .unwrap();
            audit.reject(rid, vec![5; 80], 0x1d00_ffff, 1, Some("stale".into()));
            audit.reject(rid, vec![], 0x1d00_ffff, 2, None);
            let (code, v) = call(s.clone(), id.clone(), 0, 0).await;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(v["count"], 2);
            assert_eq!(v["more"], false);
            assert_eq!(v["shares"][0]["reason"], "stale");
            assert_eq!(v["shares"][0]["header"], hex::encode([5u8; 80]));
            assert!(v["shares"][1]["header"].is_null());
            assert!(v["shares"][1]["at_ms"].as_u64().unwrap() > 0);
            let (_, v) = call(s.clone(), id.clone(), 1, 5000).await;
            assert_eq!(
                (v["next"].as_u64(), v["shares"].as_array().unwrap().len()),
                (Some(2), 1)
            );
            let (_, v) = call(s.clone(), id.clone(), 0, 1).await;
            assert_eq!(v["more"], true);

            // Credited shares carry their time and the total after them.
            audit.append_credited(rid, vec![1; 80], 0x1d00_ffff, 1, Some(HASHES_PER_TIH * 3));
            audit.append(rid, vec![2; 80], 0x1d00_ffff, 2);
            let (_, v) = get_shares(&s, &id, SharesQuery { from: 0, limit: 0 }).await;
            assert_eq!(v["shares"][0]["filled_tih"], 3.0);
            assert!(v["shares"][0]["credited_ms"].as_u64().unwrap() > 0);
            // Journaled without a sent time: sent as null.
            assert!(v["shares"][0]["sent_ms"].is_null());
            assert!(v["shares"][0]["rig_hashrate_hs"].is_null());
            assert!(v["shares"][1]["filled_tih"].is_null());
        }

        #[tokio::test]
        async fn shares_page_through_the_redemptions_tree() {
            use hashu_core::redemption::Redemption;
            use hashu_core::share::{verify_inclusion, MerkleTree, ShareLeaf};
            let rid = RedemptionId::from_bytes([7; 16]);
            let id = rid.to_string();
            let q = |from, limit| SharesQuery { from, limit };

            // A mine that keeps no share record.
            let bare = start().await;
            let (code, v) = get_shares(&bare, &id, q(0, 0)).await;
            assert_eq!(code, StatusCode::NOT_FOUND, "{v}");

            let audit = Arc::new(ShareAudit::new());
            let mut st = Arc::try_unwrap(start().await).ok().unwrap();
            st = st.with_audit(audit.clone());
            let s = Arc::new(st);
            let (code, _) = get_shares(&s, "xyz", q(0, 0)).await;
            assert_eq!(code, StatusCode::BAD_REQUEST);
            let (code, _) = get_shares(&s, &id, q(0, 0)).await;
            assert_eq!(code, StatusCode::NOT_FOUND, "not in the ledger");

            s.ledger
                .open(Redemption::new(
                    rid,
                    8,
                    "stratum+tcp://p:3333".into(),
                    "w".into(),
                ))
                .unwrap();
            let (code, v) = get_shares(&s, &id, q(0, 0)).await;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(v["leaf_count"], 0);
            assert!(v["root"].is_null());
            assert_eq!(v["more"], false);

            for i in 0..(SHARES_PAGE_MAX as u32 + 5) {
                audit.append(rid, vec![(i % 251) as u8; 80], 0x1d00_ffff, i);
            }
            // Paging: capped at the max, then the rest.
            let (_, v) = get_shares(&s, &id, q(0, 5000)).await;
            assert_eq!(v["shares"].as_array().unwrap().len(), SHARES_PAGE_MAX);
            assert_eq!(v["more"], true);
            assert_eq!(v["next"], SHARES_PAGE_MAX);
            let (_, tail) = get_shares(&s, &id, q(SHARES_PAGE_MAX as u64, 0)).await;
            assert_eq!(tail["shares"].as_array().unwrap().len(), 5);
            assert_eq!(tail["more"], false);

            // The wallet's rebuild of every leaf gives the served root.
            let mut tree = MerkleTree::new();
            for page in [&v, &tail] {
                for sh in page["shares"].as_array().unwrap() {
                    tree.push(&ShareLeaf {
                        preimage: hex::decode(sh["header"].as_str().unwrap()).unwrap(),
                        target_bits: sh["target_bits"].as_u64().unwrap() as u32,
                        ntime: sh["ntime"].as_u64().unwrap() as u32,
                        seq: sh["seq"].as_u64().unwrap(),
                    });
                }
            }
            let root = hex::encode(tree.root().unwrap());
            assert_eq!(tail["root"], root);
            assert_eq!(tail["leaf_count"], SHARES_PAGE_MAX + 5);
            let p = audit.proof(&rid, 3).unwrap();
            assert!(verify_inclusion(&p.leaf_hash, &p.proof, &p.root));

            // A small explicit limit.
            let (_, v) = get_shares(&s, &id, q(2, 3)).await;
            let seqs: Vec<u64> = v["shares"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x["seq"].as_u64().unwrap())
                .collect();
            assert_eq!(seqs, [2, 3, 4]);
        }

        #[tokio::test]
        async fn delivery_estimate_uses_the_rigs_that_fill_orders() {
            let s = start().await;
            // No live source: every accepted share (none yet).
            let Json(v) = info(State(s.clone())).await;
            assert_eq!(v["delivery"]["hashrate_source"], "all_shares", "{v}");
            assert!(v["delivery"]["hashrate_hs"].is_null(), "{v}");
            // With one, the operator's rigs only: 1.5 TH/s.
            s.controls.capacity.set_live_source(Arc::new(|| 1.5));
            let Json(v) = info(State(s.clone())).await;
            assert_eq!(v["delivery"]["hashrate_source"], "operator_rigs");
            assert_eq!(v["delivery"]["hashrate_hs"], 1.5e12);
            assert_eq!(v["delivery"]["window_s"], 300);
            assert!(v["delivery"]["rigs_down_since_ms"].is_null(), "{v}");
            assert_eq!(v["delivery"]["min_run_s"], 300);
            // What's owed and how many are open stay private.
            assert!(v["delivery"].get("queue_tih").is_none(), "{v}");
            assert!(v["delivery"].get("open_redemptions").is_none(), "{v}");
            // No router: no finish table.
            assert_eq!(v["delivery"]["finish_curve"], json!([]));
            let r = Arc::new(hashu_proxy::router::Router::new(
                "pool:3333",
                s.ledger.clone(),
            ));
            // No rigs: none either.
            assert!(finish_curve(&r, 1024, 1 << 40).is_empty());
            // Auto purchase: the budget's rigs on top of the live rate, and
            // the ETAs with the rentals the mine would make.
            assert!(v["delivery"]["available_hashrate_hs"].is_null(), "{v}");
            let _ = s.planned.set(Planned {
                extra_ths: Box::new(|| 100.0),
                finish_s: Box::new(|tih| (tih <= 4096.0).then_some(600.0)),
            });
            let Json(v) = info(State(s.clone())).await;
            assert_eq!(v["delivery"]["available_hashrate_hs"], 101.5e12);
            let c = v["delivery"]["finish_curve"].as_array().unwrap().clone();
            assert_eq!(c[0], json!([s.min_redeem_tih as f64, 600.0]));
        }

        #[test]
        fn rentals_shorten_the_finish_table_and_extend_it() {
            let router = |n: usize| {
                let mut c = curve_points(1024, 1 << 20, |h| {
                    h.iter().map(|x| Some(x / HASHES_PER_TIH as f64)).collect()
                });
                c.truncate(n);
                c
            };
            // Sooner of the two per point; the router's past the plan.
            let mut c = router(11);
            with_rentals(&mut c, 1024, 1 << 20, |tih| {
                (tih <= 4096.0).then_some(1500.0)
            });
            assert_eq!(c.len(), 11);
            assert_eq!(c[0], [1024.0, 1024.0]);
            assert_eq!(c[1], [2048.0, 1500.0]);
            assert_eq!(c[2], [4096.0, 1500.0]);
            assert_eq!(c[3], [8192.0, 8192.0]);
            // No rigs now: the plan alone, as far as it reaches.
            let mut c = Vec::new();
            with_rentals(&mut c, 1024, 1 << 20, |tih| {
                (tih <= 4096.0).then_some(1500.0)
            });
            assert_eq!(
                c,
                vec![[1024.0, 1500.0], [2048.0, 1500.0], [4096.0, 1500.0]]
            );
            // The router's table running out: the plan carries on.
            let mut c = router(1);
            with_rentals(&mut c, 1024, 1 << 20, |tih| {
                (tih <= 2048.0).then_some(5000.0)
            });
            assert_eq!(c, vec![[1024.0, 1024.0], [2048.0, 5000.0]]);
            // No plan: unchanged.
            let mut c = router(11);
            with_rentals(&mut c, 1024, 1 << 20, |_| None);
            assert_eq!(c, router(11));
        }

        #[test]
        fn the_finish_table_doubles_from_the_floor_and_stops_without_an_estimate() {
            let pts = curve_points(1024, 5000, |h| {
                h.iter().map(|x| Some(x / HASHES_PER_TIH as f64)).collect()
            });
            assert_eq!(
                pts,
                vec![
                    [1024.0, 1024.0],
                    [2048.0, 2048.0],
                    [4096.0, 4096.0],
                    [5000.0, 5000.0]
                ]
            );
            let pts = curve_points(0, 4, |h| {
                vec![Some(1.0), None, Some(3.0)]
                    .into_iter()
                    .take(h.len())
                    .collect()
            });
            assert_eq!(pts, vec![[1.0, 1.0]]);
        }

        #[tokio::test]
        async fn delivery_says_since_when_the_rigs_are_down() {
            let rigs = RigsDown::new();
            let s = Arc::new(
                Arc::into_inner(start().await)
                    .unwrap()
                    .with_rigs(rigs.clone()),
            );
            let Json(v) = info(State(s.clone())).await;
            assert!(v["delivery"]["rigs_down_since_ms"].is_null(), "{v}");
            rigs.set(Arc::new(|m| m.is_none().then_some(7_200_000)));
            let Json(v) = info(State(s.clone())).await;
            assert_eq!(v["delivery"]["rigs_down_since_ms"], 7_200_000);
        }

        #[tokio::test]
        async fn a_voucher_pasted_as_words_checks_and_redeems() {
            let s = start().await;
            let t = token(&s, 10).await;
            let words = crate::words::to_words(&t).unwrap();
            assert!(!words.contains("cashu"));
            let r = check_token(
                State(s.clone()),
                Bytes::from(json!({ "token": format!("Here you go:\n\n{words}") }).to_string()),
            )
            .await;
            let bytes = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["amount_tih"], 10, "{v}");
            assert_eq!(v["from_words"], true);
            assert_eq!(v["repaired_words"], 0);
            assert_eq!(unspent(&s, &words).await, 10);
        }

        #[tokio::test]
        async fn unpaid_request_gets_a_402_for_this_mint() {
            let s = start().await;
            let (code, h, v) = call(&s, HeaderMap::new(), body(Some(3))).await;
            assert_eq!(code, StatusCode::PAYMENT_REQUIRED, "{v}");
            let req =
                cdk::nuts::nut18::PaymentRequest::from_str(h["x-cashu"].to_str().unwrap()).unwrap();
            assert_eq!(req.amount, Some(Amount::from(3)));
            assert_eq!(req.unit, Some(tih_unit()));
            assert_eq!(req.mints, vec![MintUrl::from_str(&s.public_url).unwrap()]);
            assert!(req.transports.is_empty());
            // No amount: the smallest redemption.
            let (_, h, _) = call(&s, HeaderMap::new(), body(None)).await;
            let req =
                cdk::nuts::nut18::PaymentRequest::from_str(h["x-cashu"].to_str().unwrap()).unwrap();
            assert_eq!(req.amount, Some(Amount::from(1)));
            // A bad target is a 400 before any payment is asked for.
            let bad = Bytes::from(json!({ "pool_url": "nope", "worker_name": "w" }).to_string());
            assert_eq!(
                call(&s, HeaderMap::new(), bad).await.0,
                StatusCode::BAD_REQUEST
            );
        }

        #[tokio::test]
        async fn x_cashu_token_opens_the_redemption() {
            let s = start().await;
            let t = token(&s, 4).await;
            let (code, _, v) = call(&s, paying(&t), body(Some(4))).await;
            assert_eq!(code, StatusCode::OK, "{v}");
            assert_eq!(v["amount_tih"], 4);
            let rid = parse_id(v["redemption_id"].as_str().unwrap()).unwrap();
            // The melt opens the redemption in the background.
            let mut r = None;
            for _ in 0..100 {
                r = s.ledger.get(&rid);
                if r.is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let r = r.expect("redemption in the ledger");
            assert_eq!(r.amount_tih, 4);
            assert_eq!(r.pool_url, "stratum+tcp://pool.example:3333");
            assert_eq!(r.worker_name, "alice.rig1");
            assert_eq!(unspent(&s, &t).await, 0);
            // The same token again is spent: 400, no second redemption.
            let (code, _, v) = call(&s, paying(&t), body(Some(4))).await;
            assert_eq!(code, StatusCode::BAD_REQUEST, "{v}");
            assert_eq!(s.ledger.all().len(), 1);
        }

        #[tokio::test]
        async fn backup_pools_ride_along_with_the_redemption() {
            let s = start().await;
            let t = token(&s, 4).await;
            let req = Bytes::from(
                json!({
                    "pool_url": "stratum+tcp://pool.example:3333",
                    "worker_name": "alice.rig1",
                    "amount_tih": 4,
                    "fallback_pools": [
                        { "pool_url": "stratum+ssl://backup.example:443", "worker_name": "alice.b", "worker_password": "pw" },
                        { "pool_url": "", "worker_name": "" },
                    ],
                })
                .to_string(),
            );
            let (code, _, v) = call(&s, paying(&t), req).await;
            assert_eq!(code, StatusCode::OK, "{v}");
            let rid = parse_id(v["redemption_id"].as_str().unwrap()).unwrap();
            let mut r = None;
            for _ in 0..100 {
                r = s.ledger.get(&rid);
                if r.is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let r = r.expect("redemption in the ledger");
            assert_eq!(r.fallbacks.len(), 1);
            assert_eq!(r.fallbacks[0].pool_url, "stratum+ssl://backup.example:443");
            assert_eq!(r.fallbacks[0].authorize_password(), "pw");
            // The public status lists the backup, without its password.
            let st = redemption_json(&s, &rid).unwrap();
            assert_eq!(st["fallback_pools"][0]["worker_name"], "alice.b");
            assert!(!st.to_string().contains("\"pw\""));
            assert_eq!(st["serving_pool"], Value::Null);
            s.ledger.set_serving_pools([(rid, 1)].into_iter().collect());
            let st = redemption_json(&s, &rid).unwrap();
            assert_eq!(st["serving_pool_url"], "stratum+ssl://backup.example:443");
            assert_eq!(st["serving_worker_name"], "alice.b");
            assert_eq!(st["serving_pool_reason"], Value::Null);
            s.ledger.set_pool_faults(
                [(rid, "10 shares rejected in a row (stale)".to_string())]
                    .into_iter()
                    .collect(),
            );
            let st = redemption_json(&s, &rid).unwrap();
            assert_eq!(
                st["serving_pool_reason"],
                "10 shares rejected in a row (stale)"
            );
            // Back on the primary: no reason shown.
            s.ledger.set_serving_pools([(rid, 0)].into_iter().collect());
            let st = redemption_json(&s, &rid).unwrap();
            assert_eq!(st["serving_pool_reason"], Value::Null);

            // A bad backup is a 400 before any payment.
            let bad = Bytes::from(
                json!({
                    "pool_url": "stratum+tcp://pool.example:3333",
                    "worker_name": "w",
                    "fallback_pools": [{ "pool_url": "https://x", "worker_name": "w" }],
                })
                .to_string(),
            );
            assert_eq!(
                call(&s, HeaderMap::new(), bad).await.0,
                StatusCode::BAD_REQUEST
            );
        }

        #[tokio::test]
        async fn overpaying_redeems_the_whole_token() {
            let s = start().await;
            let t = token(&s, 6).await;
            let (code, _, v) = call(&s, paying(&t), body(Some(2))).await;
            assert_eq!(code, StatusCode::OK, "{v}");
            assert_eq!(v["amount_tih"], 6);
        }

        #[tokio::test]
        async fn short_or_foreign_tokens_get_400_and_stay_unspent() {
            let s = start().await;
            let t = token(&s, 2).await;
            let (code, _, v) = call(&s, paying(&t), body(Some(3))).await;
            assert_eq!(code, StatusCode::BAD_REQUEST);
            assert_eq!(v["code"], "insufficient");
            // Same proofs, other mint URL: not in `m`.
            let tok = Token::from_str(&t).unwrap();
            let w = fresh_wallet(&s.internal_url).await.unwrap();
            let keysets = all_keysets(&w).await.unwrap();
            let moved = Token::new(
                MintUrl::from_str("https://other.example").unwrap(),
                tok.proofs(&keysets).unwrap(),
                None,
                tih_unit(),
            )
            .to_string();
            let (code, _, v) = call(&s, paying(&moved), body(Some(1))).await;
            assert_eq!(code, StatusCode::BAD_REQUEST);
            assert_eq!(v["code"], "wrong_mint");
            assert_eq!(unspent(&s, &t).await, 2);
            assert!(s.ledger.all().is_empty());
        }

        /// The hash price endpoint lists the rate the mine bills, per epoch
        /// it sells, and that rate is what a future-epoch quote is billed.
        #[tokio::test]
        async fn hashprice_lists_the_billed_rate_per_epoch() {
            // Without epochs: one undated row at 10 sats/TiH = 10,240,000 msat/PiH.
            let s = start().await;
            let Json(v) = hashprice(State(s.clone())).await;
            assert_eq!(v["unit"], "tih");
            assert_eq!(v["tih_per_pih"], 1024);
            assert_eq!(v["issuance_paused"], false);
            let rates = v["rates"].as_array().unwrap();
            assert_eq!(rates.len(), 1);
            assert_eq!(rates[0]["epoch"], Value::Null);
            assert_eq!(rates[0]["current"], true);
            assert_eq!(rates[0]["msat_per_pih"], 10_240_000);
            assert_eq!(rates[0]["usdt_per_pih"], Value::Null);
            assert!(rates[0]["sats_per_th_day"].as_f64().unwrap() > 0.0);

            // A future-epoch quote bills the same rate: 1 PiH = 10,240 sats.
            let pricer = s.sats.clone().unwrap();
            let billed = crate::epochs::FUTURE_EPOCH_QUOTE
                .scope((), async { pricer.price(1024) })
                .await
                .unwrap();
            assert_eq!(billed * 1000, 10_240_000);

            // Epochs on, chain not read yet: nothing to price.
            let epochs =
                Arc::new(hashu_mint::epoch::Epochs::open(&[7u8; 32], vec![1, 2, 4], None).unwrap());
            let s = Arc::new(
                Arc::try_unwrap(start().await)
                    .ok()
                    .unwrap()
                    .with_epochs(Some(epochs.clone())),
            );
            let Json(v) = hashprice(State(s.clone())).await;
            assert_eq!(v["rates"], json!([]));

            // Clock read: the current epoch, then each future one in the
            // horizon (336 h default reaches two more), each with its dates.
            epochs.set_clock(hashu_core::epoch::EpochClock::new(10 * 2016 + 1000));
            let Json(v) = hashprice(State(s.clone())).await;
            let rates = v["rates"].as_array().unwrap();
            let listed: Vec<u64> = rates.iter().map(|r| r["epoch"].as_u64().unwrap()).collect();
            assert_eq!(listed[0], 10);
            assert!(listed.len() >= 2, "{v}");
            assert_eq!(listed, (10..10 + listed.len() as u64).collect::<Vec<_>>());
            assert_eq!(rates[0]["current"], true);
            assert_eq!(rates[1]["current"], false);
            for (r, next) in rates.iter().zip(rates.iter().skip(1)) {
                assert_eq!(r["msat_per_pih"], 10_240_000);
                assert_eq!(r["ends_at"], next["starts_at"]);
                assert!(r["starts_at"].as_u64() < r["ends_at"].as_u64());
            }

            // The checkout says which epoch it sells and until when.
            let Json(v) = info(State(s.clone())).await;
            assert_eq!(v["epoch"]["epoch"], 10);
            assert_eq!(v["epoch"]["closed"], false);
            assert_eq!(v["epoch"]["sales_close_at"], Value::Null);
            assert!(v["epoch"]["ends_at"].as_u64().unwrap() > now_ms() / 1000);
            // In its last day, with a day's pause: closed, and it says why.
            epochs.set_clock(hashu_core::epoch::EpochClock::new(11 * 2016 - 20));
            epochs.set_close_hours(24.0).unwrap();
            let Json(v) = info(State(s.clone())).await;
            assert_eq!(v["epoch"]["closed"], true);
            assert!(v["epoch"]["closed_reason"]
                .as_str()
                .unwrap()
                .contains("epoch 11"));
            assert_eq!(
                v["epoch"]["sales_close_at"].as_u64().unwrap(),
                v["epoch"]["ends_at"].as_u64().unwrap() - 24 * 3600
            );

            // Paused: the rates stay, flagged.
            s.controls.set_issuance_paused(true);
            let Json(v) = hashprice(State(s)).await;
            assert_eq!(v["issuance_paused"], true);
        }
    }
}
