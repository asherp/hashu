//! Login, sessions and cross-site request checks for the operator GUI and
//! control API (`--control-bind`).
//!
//! - **Login.** With `--operator-password-hash` (a bcrypt hash, the one
//!   `caddy hash-password` prints), every route needs a session: a browser
//!   gets the login page, an API call gets 401. `POST /login` checks the
//!   user and password and sets an `HttpOnly`, `SameSite=Strict` session
//!   cookie; `POST /logout` ends it. Sessions live in memory, so a restart
//!   logs everyone out.
//! - **Brute force.** Each client (Caddy's `X-Forwarded-For`) gets
//!   [`MAX_FAILURES`] wrong passwords per [`FAILURE_WINDOW`], then 429
//!   until the window passes. bcrypt runs one check at a time on a
//!   blocking thread, so a flood of guesses holds at most one core.
//! - **CSRF.** A request that can change something (anything but
//!   GET/HEAD/OPTIONS) from a browser must come from this origin
//!   (`Sec-Fetch-Site`, else `Origin`). Clients that send neither (curl,
//!   the MDK app's server) pass. This applies with login off too, since a
//!   page in the operator's browser can reach `localhost` as well.
//! - **Public status.** `GET /status` stays open for the MDK app, but
//!   without a session it leaves out each redemption's pool and worker
//!   (the buyer's pool account).
//!
//! - **App tokens.** The Hashu Operator app (hashu.me built with
//!   `HASHU_APP=operator`, on its own origin) signs in with `POST
//!   /api/session` `{ "user", "password" }` (same rate limit) and gets a
//!   bearer token for [`APP_TOKEN_TTL`]; it sends `Authorization: Bearer
//!   <token>` on every call and `DELETE /api/session` signs it out. A
//!   bearer token is never sent by the browser on its own, so requests
//!   that carry a valid one pass the cross-site check, and with login on
//!   every response allows any origin (CORS, no credentials). A token
//!   lasts [`APP_TOKEN_TTL`] from its last use, so an app in use stays
//!   signed in. With [`OperatorAuth::with_app_token_file`] the mint keeps
//!   the SHA-256 of each token (never the token) and its expiry in that
//!   file, so sign-ins survive restarts and redeploys; a new operator
//!   password ends them all. Cookie sessions stay in memory only.
//!
//! Every response also carries headers that keep the GUI out of frames
//! and caches.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{FromRequest, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use axum::Form;
use serde_json::json;
use sha2::{Digest, Sha256};

/// Session cookie name.
pub const COOKIE: &str = "hashu_operator";
/// How long a login lasts.
pub const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
/// How long an app sign-in (`POST /api/session`) lasts after its last use.
pub const APP_TOKEN_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
/// A use extends an app token only once it is this much older, so a
/// polling app rewrites the token file about once an hour, not per call.
const APP_TOKEN_RENEW_STEP: Duration = Duration::from_secs(3600);
/// Wrong passwords a client may send per [`FAILURE_WINDOW`].
pub const MAX_FAILURES: usize = 5;
pub const FAILURE_WINDOW: Duration = Duration::from_secs(15 * 60);
/// A login waits at most this long for the bcrypt check ahead of it.
const CHECK_QUEUE: Duration = Duration::from_secs(10);
/// Longest user or password accepted (bcrypt reads 72 bytes anyway).
const MAX_FIELD: usize = 256;

const LOGIN_PAGE: &str = include_str!("operator-login.html");
/// The login page with the operator icon inlined.
static LOGIN_HTML: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| crate::operator::with_icon(LOGIN_PAGE));

/// Whether the request carried a valid session (or login is off).
#[derive(Clone, Copy, Debug)]
pub struct Authed(pub bool);

pub struct OperatorAuth {
    /// `None`: login is off (loopback or demo use); CSRF checks still run.
    login: Option<Login>,
}

struct Login {
    user: String,
    hash: String,
    sessions: Mutex<HashMap<String, Instant>>,
    /// Bearer tokens of the Hashu Operator app, apart from cookie sessions.
    app_tokens: Mutex<AppTokens>,
    failures: Mutex<HashMap<String, VecDeque<Instant>>>,
    checking: tokio::sync::Semaphore,
}

/// Outcome of a password check.
#[derive(Debug, PartialEq, Eq)]
pub enum LoginResult {
    Ok(String),
    Wrong,
    Limited,
    Busy,
}

impl OperatorAuth {
    /// Login off: every request is the operator's (CSRF checks still apply).
    pub fn open() -> Self {
        Self { login: None }
    }

    /// Login on, for `user` with bcrypt `hash`. Fails on a malformed hash,
    /// so a typo in .env stops the mint instead of locking the GUI.
    pub fn with_password_hash(user: &str, hash: &str) -> anyhow::Result<Self> {
        let hash = hash.trim().to_string();
        let user = user.trim().to_string();
        anyhow::ensure!(!user.is_empty(), "operator user must not be empty");
        // A malformed hash is an error; a well-formed one just says false.
        bcrypt::verify("", &hash).map_err(|e| {
            anyhow::anyhow!("operator password hash is not a bcrypt hash ({e}); make one with `caddy hash-password`")
        })?;
        let app_tokens = Mutex::new(AppTokens::new(&hash));
        Ok(Self {
            login: Some(Login {
                user,
                hash,
                sessions: Mutex::new(HashMap::new()),
                app_tokens,
                failures: Mutex::new(HashMap::new()),
                checking: tokio::sync::Semaphore::new(1),
            }),
        })
    }

    /// Keep app sign-ins in `path` (hashes and expiries only), loading the
    /// ones saved there. An unreadable file, or one saved for another
    /// password, is logged and replaced: the app then asks to sign in again.
    pub fn with_app_token_file(self, path: PathBuf) -> Self {
        if let Some(l) = &self.login {
            l.app_tokens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .load(path, now_ms());
        }
        self
    }

    pub fn login_enabled(&self) -> bool {
        self.login.is_some()
    }

    /// Whether `headers` carry a live session or app token (always true
    /// with login off).
    pub fn authed(&self, headers: &HeaderMap) -> bool {
        let Some(l) = &self.login else {
            return true;
        };
        if self.authed_bearer(headers) {
            return true;
        }
        let Some(token) = cookie(headers, COOKIE) else {
            return false;
        };
        live(&l.sessions, token)
    }

    /// Whether `headers` carry a live app token (`Authorization: Bearer`).
    /// Always false with login off, so the cross-site check stays on there.
    pub fn authed_bearer(&self, headers: &HeaderMap) -> bool {
        match (&self.login, bearer(headers)) {
            (Some(l), Some(token)) => l
                .app_tokens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .check(token, now_ms()),
            _ => false,
        }
    }

    /// Check `user`/`password` for `client`; on success, a new session token.
    pub async fn login(&self, client: &str, user: &str, password: &str) -> LoginResult {
        self.sign_in(client, user, password, false).await
    }

    /// [`Self::login`] for the app: a bearer token for [`APP_TOKEN_TTL`].
    pub async fn login_app(&self, client: &str, user: &str, password: &str) -> LoginResult {
        self.sign_in(client, user, password, true).await
    }

    async fn sign_in(&self, client: &str, user: &str, password: &str, app: bool) -> LoginResult {
        let Some(l) = &self.login else {
            return LoginResult::Wrong;
        };
        if l.recent_failures(client) >= MAX_FAILURES {
            return LoginResult::Limited;
        }
        let Ok(Ok(_permit)) = tokio::time::timeout(CHECK_QUEUE, l.checking.acquire()).await else {
            return LoginResult::Busy;
        };
        // Run bcrypt whatever the user, so timing says nothing about it.
        let (hash, pw) = (l.hash.clone(), password.to_string());
        let pw_ok = tokio::task::spawn_blocking(move || bcrypt::verify(pw, &hash).unwrap_or(false))
            .await
            .unwrap_or(false);
        let user_ok = constant_time_eq(user.trim().as_bytes(), l.user.as_bytes());
        if pw_ok && user_ok {
            let token = {
                let mut b = [0u8; 32];
                rand::Rng::fill(&mut rand::thread_rng(), &mut b[..]);
                hex::encode(b)
            };
            if app {
                l.app_tokens
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(&token, now_ms());
            } else {
                l.sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(token.clone(), Instant::now() + SESSION_TTL);
            }
            LoginResult::Ok(token)
        } else {
            l.fail(client);
            LoginResult::Wrong
        }
    }

    pub fn logout(&self, headers: &HeaderMap) {
        if let (Some(l), Some(token)) = (&self.login, cookie(headers, COOKIE)) {
            l.sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(token);
        }
    }

    /// End the app token in `headers`, if any.
    pub fn logout_app(&self, headers: &HeaderMap) {
        if let (Some(l), Some(token)) = (&self.login, bearer(headers)) {
            l.app_tokens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(token);
        }
    }
}

/// The app's bearer tokens, by SHA-256 so the file never holds one, with
/// each expiry in Unix ms (wall clock, so it means the same after a restart).
struct AppTokens {
    expiry_ms: HashMap<String, u64>,
    /// Where they are saved; `None` keeps them in memory only.
    path: Option<PathBuf>,
    /// SHA-256 of the operator password hash: a file saved under another
    /// password is not loaded, so changing the password signs everyone out.
    password: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AppTokenFile {
    password: String,
    tokens: HashMap<String, u64>,
}

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

const TTL_MS: u64 = APP_TOKEN_TTL.as_millis() as u64;
const RENEW_MS: u64 = APP_TOKEN_RENEW_STEP.as_millis() as u64;

impl AppTokens {
    fn new(password_hash: &str) -> Self {
        Self {
            expiry_ms: HashMap::new(),
            path: None,
            password: sha256_hex(password_hash),
        }
    }

    fn load(&mut self, path: PathBuf, now: u64) {
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<AppTokenFile>(&bytes) {
                Ok(f) if f.password == self.password => {
                    self.expiry_ms = f.tokens;
                    self.expiry_ms.retain(|_, exp| *exp > now);
                    tracing::info!(n = self.expiry_ms.len(), "loaded operator app sign-ins");
                }
                Ok(_) => tracing::info!(
                    path = %path.display(),
                    "operator password changed: earlier app sign-ins ended"
                ),
                Err(e) => tracing::warn!(
                    path = %path.display(),
                    "unreadable operator app sign-ins ({e}); starting without them"
                ),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                path = %path.display(),
                "could not read operator app sign-ins ({e}); starting without them"
            ),
        }
        self.path = Some(path);
        self.save();
    }

    fn insert(&mut self, token: &str, now: u64) {
        self.expiry_ms.retain(|_, exp| *exp > now);
        self.expiry_ms.insert(sha256_hex(token), now + TTL_MS);
        self.save();
    }

    /// Whether `token` is live; a use extends it to [`APP_TOKEN_TTL`] from
    /// `now` (saved at most once per [`APP_TOKEN_RENEW_STEP`]).
    fn check(&mut self, token: &str, now: u64) -> bool {
        let before = self.expiry_ms.len();
        self.expiry_ms.retain(|_, exp| *exp > now);
        let mut dirty = self.expiry_ms.len() != before;
        let live = match self.expiry_ms.get_mut(&sha256_hex(token)) {
            Some(exp) => {
                if now + TTL_MS >= *exp + RENEW_MS {
                    *exp = now + TTL_MS;
                    dirty = true;
                }
                true
            }
            None => false,
        };
        if dirty {
            self.save();
        }
        live
    }

    fn remove(&mut self, token: &str) {
        if self.expiry_ms.remove(&sha256_hex(token)).is_some() {
            self.save();
        }
    }

    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let f = AppTokenFile {
            password: self.password.clone(),
            tokens: self.expiry_ms.clone(),
        };
        if let Err(e) = write_private(path, &serde_json::to_vec_pretty(&f).unwrap_or_default()) {
            tracing::warn!(path = %path.display(), "could not save operator app sign-ins: {e}");
        }
    }
}

/// Write `bytes` to `path` readable by its owner only, via a temp file so a
/// crash never leaves half a file.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// Whether `token` is in `map` and not expired (dropping expired ones).
fn live(map: &Mutex<HashMap<String, Instant>>, token: &str) -> bool {
    let now = Instant::now();
    let mut m = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    m.retain(|_, exp| *exp > now);
    m.contains_key(token)
}

/// The token of an `Authorization: Bearer <token>` header.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = v.trim().split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

impl Login {
    fn recent_failures(&self, client: &str) -> usize {
        let mut f = self
            .failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cutoff = Instant::now().checked_sub(FAILURE_WINDOW);
        f.retain(|_, q| {
            while q.front().is_some_and(|t| cutoff.is_some_and(|c| *t < c)) {
                q.pop_front();
            }
            !q.is_empty()
        });
        f.get(client).map_or(0, VecDeque::len)
    }

    fn fail(&self, client: &str) {
        self.failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(client.to_string())
            .or_default()
            .push_back(Instant::now());
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Value of cookie `name`.
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == name && !v.is_empty()).then_some(v)
        })
}

/// Whether a state-changing request may proceed: from this origin, or from
/// a client that is not a browser (no `Sec-Fetch-Site`, no `Origin`).
pub fn same_origin(headers: &HeaderMap) -> bool {
    let get = |h: &str| headers.get(h).and_then(|v| v.to_str().ok());
    if let Some(site) = get("sec-fetch-site") {
        // "none": typed in the address bar or a bookmark.
        return matches!(site, "same-origin" | "none");
    }
    let Some(origin) = get("origin") else {
        return true;
    };
    let host = get("x-forwarded-host").or_else(|| get("host"));
    let origin_host = origin
        .split_once("://")
        .map(|(_, h)| h)
        .unwrap_or(origin)
        .trim_end_matches('/');
    host.is_some_and(|h| h.eq_ignore_ascii_case(origin_host))
}

/// Who is logging in, for the lockout. Behind Caddy (a peer on loopback
/// or a private network) that is the first `X-Forwarded-For` value, which
/// Caddy sets from the real client. A peer on a public address reached the
/// mine directly: its own address counts and the header is ignored, so it
/// can't claim a fresh "client" for every guess.
pub(crate) fn client_of(headers: &HeaderMap, peer: Option<std::net::IpAddr>) -> String {
    if let Some(ip) = peer.filter(|ip| hashu_proxy::upstream::is_public_ip(*ip)) {
        return ip.to_string();
    }
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| peer.map(|ip| ip.to_string()))
        .unwrap_or_else(|| "unknown".into())
}

/// The TCP peer, when the server was started with connect info.
fn peer_of(req: &Request) -> Option<std::net::IpAddr> {
    req.extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip())
}

#[derive(serde::Deserialize)]
struct LoginForm {
    #[serde(default)]
    user: String,
    #[serde(default)]
    password: String,
}

fn login_page(status: StatusCode, msg: &str) -> Response {
    let note = if msg.is_empty() {
        String::new()
    } else {
        format!(r#"<p class="err" role="alert">{msg}</p>"#)
    };
    (status, Html(LOGIN_HTML.replace("<!--NOTE-->", &note))).into_response()
}

/// Path prefix Caddy mounts the GUI under (`X-Forwarded-Prefix`), for the
/// cookie's `Path`.
fn prefix(headers: &HeaderMap) -> String {
    let p = headers
        .get("x-forwarded-prefix")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim_end_matches('/');
    if p.starts_with('/')
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-_".contains(&b))
    {
        p.to_string()
    } else {
        String::new()
    }
}

fn session_cookie(headers: &HeaderMap, value: &str, max_age: u64) -> String {
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|p| p.eq_ignore_ascii_case("https"));
    format!(
        "{COOKIE}={value}; Path={}/; Max-Age={max_age}; HttpOnly; SameSite=Strict{}",
        prefix(headers),
        if secure { "; Secure" } else { "" }
    )
}

async fn handle_login(auth: &OperatorAuth, req: Request) -> Response {
    let headers = req.headers().clone();
    let peer = peer_of(&req);
    let Ok(Form(f)) = Form::<LoginForm>::from_request(req, &()).await else {
        return login_page(StatusCode::BAD_REQUEST, "Enter the user and password.");
    };
    if f.user.len() > MAX_FIELD || f.password.len() > MAX_FIELD {
        return login_page(StatusCode::BAD_REQUEST, "Wrong user or password.");
    }
    let client = client_of(&headers, peer);
    match auth.login(&client, &f.user, &f.password).await {
        LoginResult::Ok(token) => {
            tracing::info!(%client, "operator logged in");
            let mut r = (StatusCode::SEE_OTHER, [(header::LOCATION, "./")]).into_response();
            if let Ok(v) =
                HeaderValue::from_str(&session_cookie(&headers, &token, SESSION_TTL.as_secs()))
            {
                r.headers_mut().insert(header::SET_COOKIE, v);
            }
            r
        }
        LoginResult::Wrong => {
            tracing::warn!(%client, "operator login failed");
            login_page(StatusCode::UNAUTHORIZED, "Wrong user or password.")
        }
        LoginResult::Limited => {
            tracing::warn!(%client, "operator login rate limited");
            login_page(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many wrong passwords. Try again in 15 minutes.",
            )
        }
        LoginResult::Busy => login_page(
            StatusCode::SERVICE_UNAVAILABLE,
            "The server is busy checking other logins. Try again shortly.",
        ),
    }
}

#[derive(serde::Deserialize)]
struct AppLogin {
    #[serde(default)]
    user: String,
    #[serde(default)]
    password: String,
}

fn json_error(status: StatusCode, msg: &str) -> Response {
    (status, axum::Json(json!({ "error": msg }))).into_response()
}

/// `POST /api/session` `{ user, password }`: an app token.
async fn handle_app_login(auth: &OperatorAuth, req: Request) -> Response {
    let headers = req.headers().clone();
    let peer = peer_of(&req);
    let Ok(axum::Json(f)) = axum::Json::<AppLogin>::from_request(req, &()).await else {
        return json_error(StatusCode::BAD_REQUEST, "send JSON { user, password }");
    };
    if f.user.len() > MAX_FIELD || f.password.len() > MAX_FIELD {
        return json_error(StatusCode::UNAUTHORIZED, "Wrong user or password.");
    }
    let client = client_of(&headers, peer);
    match auth.login_app(&client, &f.user, &f.password).await {
        LoginResult::Ok(token) => {
            tracing::info!(%client, "operator signed in from the app");
            axum::Json(json!({
                "token": token,
                "user": f.user.trim(),
                "expires_in_s": APP_TOKEN_TTL.as_secs(),
            }))
            .into_response()
        }
        LoginResult::Wrong => {
            tracing::warn!(%client, "operator app sign-in failed");
            json_error(StatusCode::UNAUTHORIZED, "Wrong user or password.")
        }
        LoginResult::Limited => {
            tracing::warn!(%client, "operator app sign-in rate limited");
            json_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many wrong passwords. Try again in 15 minutes.",
            )
        }
        LoginResult::Busy => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "The server is busy checking other logins. Try again shortly.",
        ),
    }
}

/// Middleware for the operator router: security headers, CSRF check,
/// login/logout, and the session gate.
pub async fn guard(
    State(auth): State<Arc<OperatorAuth>>,
    mut req: Request,
    next: Next,
) -> Response {
    let resp = match gate(&auth, &mut req).await {
        Some(r) => r,
        None => next.run(req).await,
    };
    let resp = with_security_headers(resp);
    if auth.login_enabled() {
        with_cors(resp)
    } else {
        resp
    }
}

/// CORS for the Hashu Operator app on another origin. Only with login on:
/// then every route needs a bearer token (or a `SameSite=Strict` cookie a
/// cross-origin fetch never carries), so allowing any origin to read
/// answers gives a page nothing it could not fetch itself.
fn with_cors(mut r: Response) -> Response {
    let h = r.headers_mut();
    let set = |h: &mut HeaderMap, k: &'static str, v: &'static str| {
        h.insert(k, HeaderValue::from_static(v));
    };
    set(h, "access-control-allow-origin", "*");
    set(
        h,
        "access-control-allow-headers",
        "authorization, content-type",
    );
    set(
        h,
        "access-control-allow-methods",
        "GET, POST, DELETE, OPTIONS",
    );
    set(h, "access-control-max-age", "600");
    r
}

/// `Some(response)` answers the request here; `None` passes it on.
async fn gate(auth: &OperatorAuth, req: &mut Request) -> Option<Response> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let safe = matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);
    // CORS preflight for the app: answered here, before the session gate.
    if method == Method::OPTIONS && auth.login_enabled() {
        return Some(StatusCode::NO_CONTENT.into_response());
    }
    // The app signs in cross-site; the password and rate limit guard it.
    let app_login = method == Method::POST && path == "/api/session" && auth.login_enabled();
    if !safe && !app_login && !same_origin(req.headers()) && !auth.authed_bearer(req.headers()) {
        tracing::warn!(%method, %path, "refused a cross-site operator request");
        return Some(
            (
                StatusCode::FORBIDDEN,
                axum::Json(json!({ "error": "cross-site request refused" })),
            )
                .into_response(),
        );
    }
    match (method.clone(), path.as_str()) {
        (Method::POST, "/login") if auth.login_enabled() => {
            let r = std::mem::replace(req, Request::new(Body::empty()));
            return Some(handle_login(auth, r).await);
        }
        (Method::GET, "/login") if auth.login_enabled() => {
            return Some(login_page(StatusCode::OK, ""));
        }
        (Method::POST, "/api/session") if auth.login_enabled() => {
            let r = std::mem::replace(req, Request::new(Body::empty()));
            return Some(handle_app_login(auth, r).await);
        }
        (Method::DELETE, "/api/session") if auth.login_enabled() => {
            auth.logout_app(req.headers());
            return Some(StatusCode::NO_CONTENT.into_response());
        }
        (Method::POST, "/logout") if auth.login_enabled() => {
            auth.logout(req.headers());
            let mut r = (StatusCode::SEE_OTHER, [(header::LOCATION, "./")]).into_response();
            if let Ok(v) = HeaderValue::from_str(&session_cookie(req.headers(), "", 0)) {
                r.headers_mut().insert(header::SET_COOKIE, v);
            }
            return Some(r);
        }
        _ => {}
    }
    let authed = auth.authed(req.headers());
    req.extensions_mut().insert(Authed(authed));
    if authed || (matches!(method, Method::GET | Method::HEAD) && path == "/status") {
        return None;
    }
    let wants_html = req
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/html"));
    Some(if method == Method::GET && wants_html {
        login_page(StatusCode::UNAUTHORIZED, "")
    } else {
        (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({ "error": "log in at the operator page first" })),
        )
            .into_response()
    })
}

fn with_security_headers(mut r: Response) -> Response {
    let h = r.headers_mut();
    let set = |h: &mut HeaderMap, k: &'static str, v: &'static str| {
        h.insert(k, HeaderValue::from_static(v));
    };
    set(h, "x-frame-options", "DENY");
    set(h, "x-content-type-options", "nosniff");
    set(h, "referrer-policy", "no-referrer");
    set(h, "cache-control", "no-store");
    set(
        h,
        "content-security-policy",
        "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; \
         frame-ancestors 'none'; form-action 'self'; base-uri 'none'; object-src 'none'",
    );
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdrs(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn same_origin_rules() {
        assert!(same_origin(&hdrs(&[])), "curl and servers pass");
        assert!(same_origin(&hdrs(&[("sec-fetch-site", "same-origin")])));
        assert!(!same_origin(&hdrs(&[("sec-fetch-site", "cross-site")])));
        assert!(!same_origin(&hdrs(&[("sec-fetch-site", "same-site")])));
        assert!(same_origin(&hdrs(&[
            ("origin", "https://mint.example.com"),
            ("host", "mint.example.com")
        ])));
        assert!(!same_origin(&hdrs(&[
            ("origin", "https://evil.example"),
            ("host", "mint.example.com")
        ])));
        assert!(!same_origin(&hdrs(&[
            ("origin", "null"),
            ("host", "mint.example.com")
        ])));
    }

    #[test]
    fn cookie_parsing() {
        let h = hdrs(&[("cookie", "a=1; hashu_operator=abc; b=2")]);
        assert_eq!(cookie(&h, COOKIE), Some("abc"));
        assert_eq!(
            cookie(&hdrs(&[("cookie", "hashu_operator=")]), COOKIE),
            None
        );
    }

    #[test]
    fn cookie_path_follows_prefix() {
        let h = hdrs(&[
            ("x-forwarded-prefix", "/operator"),
            ("x-forwarded-proto", "https"),
        ]);
        let c = session_cookie(&h, "t", 60);
        assert!(c.contains("Path=/operator/;"), "{c}");
        assert!(c.ends_with("; Secure"), "{c}");
        let c = session_cookie(&hdrs(&[("x-forwarded-prefix", "/x;Domain=evil")]), "t", 60);
        assert!(c.contains("Path=/;"), "{c}");
        assert!(!c.contains("Secure"));
    }

    #[test]
    fn malformed_hash_is_refused() {
        assert!(OperatorAuth::with_password_hash("operator", "plaintext").is_err());
    }

    #[tokio::test]
    async fn login_sessions_and_rate_limit() {
        // Low cost so the test is quick.
        let hash = bcrypt::hash("hunter22", 4).unwrap();
        let auth = OperatorAuth::with_password_hash("operator", &hash).unwrap();
        assert!(!auth.authed(&HeaderMap::new()));

        let LoginResult::Ok(token) = auth.login("1.2.3.4", "operator", "hunter22").await else {
            panic!("right password refused");
        };
        let h = hdrs(&[("cookie", &format!("{COOKIE}={token}"))]);
        assert!(auth.authed(&h));
        assert!(!auth.authed(&hdrs(&[("cookie", "hashu_operator=forged")])));
        auth.logout(&h);
        assert!(!auth.authed(&h));

        assert_eq!(
            auth.login("1.2.3.4", "root", "hunter22").await,
            LoginResult::Wrong
        );
        for _ in 1..MAX_FAILURES {
            assert_eq!(
                auth.login("1.2.3.4", "operator", "nope").await,
                LoginResult::Wrong
            );
        }
        // Locked out, even with the right password; other clients are not.
        assert_eq!(
            auth.login("1.2.3.4", "operator", "hunter22").await,
            LoginResult::Limited
        );
        assert!(matches!(
            auth.login("5.6.7.8", "operator", "hunter22").await,
            LoginResult::Ok(_)
        ));
    }

    async fn send(app: &axum::Router, req: Request) -> (StatusCode, HeaderMap, String) {
        use tower::ServiceExt;
        let r = app.clone().oneshot(req).await.unwrap();
        let (status, headers) = (r.status(), r.headers().clone());
        let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    fn app(auth: OperatorAuth) -> axum::Router {
        axum::Router::new()
            .route("/", axum::routing::get(|| async { "gui" }))
            .route("/api/controls", axum::routing::post(|| async { "changed" }))
            .route(
                "/status",
                axum::routing::get(|a: Option<axum::Extension<Authed>>| async move {
                    format!("authed={}", a.is_some_and(|a| a.0 .0))
                }),
            )
            .layer(axum::middleware::from_fn_with_state(Arc::new(auth), guard))
    }

    #[tokio::test]
    async fn guard_end_to_end() {
        let hash = bcrypt::hash("hunter22", 4).unwrap();
        let app = app(OperatorAuth::with_password_hash("operator", &hash).unwrap());
        let get = |path: &str, html: bool| {
            let mut b = Request::builder().uri(path);
            if html {
                b = b.header(header::ACCEPT, "text/html");
            }
            b.body(Body::empty()).unwrap()
        };

        // Browser gets the login page, API gets 401, status is public.
        let (st, h, body) = send(&app, get("/", true)).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert!(body.contains(r#"action="login""#));
        assert!(body.contains(r#"rel="icon" type="image/png""#));
        assert!(!body.contains("<!--HASHU_ICON-->"));
        assert_eq!(h["x-frame-options"], "DENY");
        assert!(h["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'"));
        assert_eq!(
            send(&app, get("/", false)).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(send(&app, get("/status", false)).await.2, "authed=false");

        // A cross-site form post is refused before anything else.
        let csrf = Request::builder()
            .method(Method::POST)
            .uri("/api/controls")
            .header("sec-fetch-site", "cross-site")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(r#"{"issuance_paused":true,"x":"="}"#))
            .unwrap();
        assert_eq!(send(&app, csrf).await.0, StatusCode::FORBIDDEN);

        // Log in, then the session works.
        let login = Request::builder()
            .method(Method::POST)
            .uri("/login")
            .header("sec-fetch-site", "same-origin")
            .header("x-forwarded-prefix", "/operator")
            .header("x-forwarded-proto", "https")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("user=operator&password=hunter22"))
            .unwrap();
        let (st, h, _) = send(&app, login).await;
        assert_eq!(st, StatusCode::SEE_OTHER);
        let set = h[header::SET_COOKIE].to_str().unwrap().to_string();
        assert!(
            set.contains("HttpOnly") && set.contains("SameSite=Strict") && set.contains("Secure")
        );
        assert!(set.contains("Path=/operator/"));
        let cookie = set.split(';').next().unwrap().to_string();
        let authed = |req: axum::http::request::Builder| {
            req.header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            send(&app, authed(Request::builder().uri("/"))).await.2,
            "gui"
        );
        assert_eq!(
            send(&app, authed(Request::builder().uri("/status")))
                .await
                .2,
            "authed=true"
        );
        let post = Request::builder()
            .method(Method::POST)
            .uri("/api/controls")
            .header("sec-fetch-site", "same-origin");
        assert_eq!(send(&app, authed(post)).await.2, "changed");

        // Even logged in, a cross-site post is refused.
        let post = Request::builder()
            .method(Method::POST)
            .uri("/api/controls")
            .header("origin", "https://evil.example")
            .header("host", "mint.example.com");
        assert_eq!(send(&app, authed(post)).await.0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn app_tokens_work_cross_site() {
        let hash = bcrypt::hash("hunter22", 4).unwrap();
        let app = app(OperatorAuth::with_password_hash("operator", &hash).unwrap());

        // Preflight from the app's origin.
        let pre = Request::builder()
            .method(Method::OPTIONS)
            .uri("/api/controls")
            .header("origin", "https://operator.example.com")
            .header("sec-fetch-site", "cross-site")
            .body(Body::empty())
            .unwrap();
        let (st, h, _) = send(&app, pre).await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        assert_eq!(h["access-control-allow-origin"], "*");
        assert!(h["access-control-allow-headers"]
            .to_str()
            .unwrap()
            .contains("authorization"));

        let login = |pw: &str| {
            Request::builder()
                .method(Method::POST)
                .uri("/api/session")
                .header("sec-fetch-site", "cross-site")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"user":"operator","password":"{pw}"}}"#
                )))
                .unwrap()
        };
        assert_eq!(send(&app, login("nope")).await.0, StatusCode::UNAUTHORIZED);
        let (st, _, body) = send(&app, login("hunter22")).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let token = v["token"].as_str().unwrap().to_string();
        assert_eq!(v["expires_in_s"], APP_TOKEN_TTL.as_secs());

        let post = |auth: &str| {
            Request::builder()
                .method(Method::POST)
                .uri("/api/controls")
                .header("sec-fetch-site", "cross-site")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .unwrap()
        };
        let (st, _, body) = send(&app, post(&format!("Bearer {token}"))).await;
        assert_eq!((st, body.as_str()), (StatusCode::OK, "changed"));
        // A forged token is still a cross-site request.
        assert_eq!(
            send(&app, post("Bearer forged")).await.0,
            StatusCode::FORBIDDEN
        );
        // A token is not a cookie session, nor the other way round.
        let as_cookie = Request::builder()
            .uri("/")
            .header(header::COOKIE, format!("{COOKIE}={token}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, as_cookie).await.0, StatusCode::UNAUTHORIZED);

        // Sign out ends it.
        let out = Request::builder()
            .method(Method::DELETE)
            .uri("/api/session")
            .header("sec-fetch-site", "cross-site")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, out).await.0, StatusCode::NO_CONTENT);
        let get = Request::builder()
            .uri("/")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, get).await.0, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn app_tokens_slide_with_use() {
        let mut t = AppTokens::new("hash");
        let t0 = 1_000_000;
        t.insert("tok", t0);
        let exp0 = t.expiry_ms[&sha256_hex("tok")];
        assert_eq!(exp0, t0 + TTL_MS);
        assert!(!t.check("other", t0));
        // A use within the renew step leaves the expiry alone.
        assert!(t.check("tok", t0 + RENEW_MS - 1));
        assert_eq!(t.expiry_ms[&sha256_hex("tok")], exp0);
        // A later use pushes it out a full TTL from then.
        let t1 = t0 + TTL_MS - 1;
        assert!(t.check("tok", t1));
        assert_eq!(t.expiry_ms[&sha256_hex("tok")], t1 + TTL_MS);
        // Unused for a TTL: gone.
        assert!(!t.check("tok", t1 + TTL_MS));
        assert!(t.expiry_ms.is_empty());
        t.remove("tok"); // no-op
    }

    #[tokio::test]
    async fn app_tokens_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("operator-app-tokens.json");
        let hash = bcrypt::hash("hunter22", 4).unwrap();
        let auth = OperatorAuth::with_password_hash("operator", &hash)
            .unwrap()
            .with_app_token_file(file.clone());
        let LoginResult::Ok(token) = auth.login_app("1.2.3.4", "operator", "hunter22").await else {
            panic!("right password refused");
        };
        let h = hdrs(&[("authorization", &format!("Bearer {token}"))]);
        assert!(auth.authed_bearer(&h));
        // Only the token's hash is on disk, readable by its owner only.
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(!saved.contains(&token));
        assert!(saved.contains(&sha256_hex(&token)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // "Restart": a new mint with the same password keeps the sign-in.
        let restarted = || {
            OperatorAuth::with_password_hash("operator", &hash)
                .unwrap()
                .with_app_token_file(file.clone())
        };
        let again = restarted();
        assert!(again.authed_bearer(&h));
        assert!(!again.authed_bearer(&hdrs(&[("authorization", "Bearer forged")])));

        // Signing out ends it for later restarts too.
        again.logout_app(&h);
        assert!(!again.authed_bearer(&h));
        assert!(!restarted().authed_bearer(&h));

        // A new password ends every earlier sign-in.
        let LoginResult::Ok(token) = restarted()
            .login_app("1.2.3.4", "operator", "hunter22")
            .await
        else {
            panic!("right password refused");
        };
        let h = hdrs(&[("authorization", &format!("Bearer {token}"))]);
        assert!(restarted().authed_bearer(&h));
        let new_hash = bcrypt::hash("hunter23", 4).unwrap();
        let changed = OperatorAuth::with_password_hash("operator", &new_hash)
            .unwrap()
            .with_app_token_file(file.clone());
        assert!(!changed.authed_bearer(&h));
        assert!(!restarted().authed_bearer(&h));
    }

    #[test]
    fn unreadable_app_token_file_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("operator-app-tokens.json");
        std::fs::write(&file, "not json").unwrap();
        let hash = bcrypt::hash("hunter22", 4).unwrap();
        let auth = OperatorAuth::with_password_hash("operator", &hash)
            .unwrap()
            .with_app_token_file(file.clone());
        assert!(!auth.authed_bearer(&hdrs(&[("authorization", "Bearer x")])));
        // Rewritten as a valid, empty file.
        let f: AppTokenFile = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert!(f.tokens.is_empty());

        // A directory in the way: logged, and the mint still runs.
        let blocked = dir.path().join("dir");
        std::fs::create_dir(&blocked).unwrap();
        let auth = OperatorAuth::with_password_hash("operator", &hash)
            .unwrap()
            .with_app_token_file(blocked);
        assert!(!auth.authed_bearer(&hdrs(&[("authorization", "Bearer x")])));
        // Login off: nothing to keep.
        let _ = OperatorAuth::open().with_app_token_file(file);
    }

    #[tokio::test]
    async fn no_cors_with_login_off() {
        let app = app(OperatorAuth::open());
        let get = Request::builder().uri("/").body(Body::empty()).unwrap();
        let (_, h, _) = send(&app, get).await;
        assert!(h.get("access-control-allow-origin").is_none());
        // A bearer header does not lift the cross-site check either.
        let post = Request::builder()
            .method(Method::POST)
            .uri("/api/controls")
            .header("sec-fetch-site", "cross-site")
            .header(header::AUTHORIZATION, "Bearer anything")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, post).await.0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn open_auth_lets_everyone_in() {
        let auth = OperatorAuth::open();
        assert!(auth.authed(&HeaderMap::new()));
        assert!(!auth.login_enabled());
    }

    /// The login form and the app sign-in through the guard: the page, bad
    /// and oversized input, wrong passwords until the lockout, and logout.
    #[tokio::test]
    async fn login_routes_refuse_bad_input_and_lock_out() {
        let hash = bcrypt::hash("hunter22", 4).unwrap();
        let app = app(OperatorAuth::with_password_hash("operator", &hash).unwrap());
        let page = Request::builder()
            .uri("/login")
            .body(Body::empty())
            .unwrap();
        let (st, _, body) = send(&app, page).await;
        assert_eq!(st, StatusCode::OK);
        assert!(body.contains("password"));

        let form = |body: String| {
            Request::builder()
                .method(Method::POST)
                .uri("/login")
                .header("sec-fetch-site", "same-origin")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap()
        };
        let json = |body: String| {
            Request::builder()
                .method(Method::POST)
                .uri("/api/session")
                .header("sec-fetch-site", "cross-site")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        let long = "x".repeat(MAX_FIELD + 1);
        // Not a form at all.
        let not_form = Request::builder()
            .method(Method::POST)
            .uri("/login")
            .header("sec-fetch-site", "same-origin")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap();
        assert_eq!(send(&app, not_form).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(
            send(&app, form(format!("user={long}&password=p"))).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            send(&app, json("{".into())).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            send(&app, json(format!(r#"{{"user":"{long}"}}"#))).await.0,
            StatusCode::UNAUTHORIZED
        );
        for _ in 0..MAX_FAILURES {
            let (st, _, _) = send(&app, form("user=operator&password=nope".into())).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED);
        }
        let (st, _, body) = send(&app, form("user=operator&password=hunter22".into())).await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{body}");
        let (st, _, _) = send(
            &app,
            json(r#"{"user":"operator","password":"hunter22"}"#.into()),
        )
        .await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);

        let out = Request::builder()
            .method(Method::POST)
            .uri("/logout")
            .header("sec-fetch-site", "same-origin")
            .body(Body::empty())
            .unwrap();
        let (st, h, _) = send(&app, out).await;
        assert_eq!(st, StatusCode::SEE_OTHER);
        assert!(h[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .contains("Max-Age=0"));
    }

    /// A client that reaches the mine directly (not through Caddy) can't
    /// dodge the lockout by sending a new `X-Forwarded-For` with each guess:
    /// its own address is what counts.
    #[tokio::test]
    async fn a_direct_client_cant_rename_itself_past_the_lockout() {
        let hash = bcrypt::hash("hunter22", 4).unwrap();
        let auth = Arc::new(OperatorAuth::with_password_hash("operator", &hash).unwrap());
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { "gui" }))
            .layer(axum::middleware::from_fn_with_state(auth.clone(), guard));
        let guess = |peer: &str, fwd: String, pw: &str| {
            let mut r = Request::builder()
                .method(Method::POST)
                .uri("/login")
                .header("sec-fetch-site", "same-origin")
                .header("x-forwarded-for", fwd)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("user=operator&password={pw}")))
                .unwrap();
            r.extensions_mut().insert(axum::extract::ConnectInfo(
                peer.parse::<std::net::SocketAddr>().unwrap(),
            ));
            r
        };
        for i in 0..MAX_FAILURES {
            let r = guess("8.8.4.4:40000", format!("10.0.0.{i}"), "nope");
            assert_eq!(send(&app, r).await.0, StatusCode::UNAUTHORIZED);
        }
        let r = guess("8.8.4.4:40001", "10.9.9.9".into(), "hunter22");
        assert_eq!(send(&app, r).await.0, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            auth.login.as_ref().unwrap().recent_failures("8.8.4.4"),
            MAX_FAILURES
        );
        // Behind Caddy (a private peer), each forwarded client is its own.
        let r = guess("172.18.0.5:5000", "9.9.9.9".into(), "hunter22");
        assert_eq!(send(&app, r).await.0, StatusCode::SEE_OTHER);
    }

    /// With login off there is no password to guess: sign-in always fails
    /// and the login routes are not served.
    #[tokio::test]
    async fn login_off_takes_no_password() {
        let auth = OperatorAuth::open();
        assert_eq!(auth.login("c", "", "").await, LoginResult::Wrong);
        assert_eq!(auth.login_app("c", "", "").await, LoginResult::Wrong);
        // Nothing to sign out of either.
        auth.logout(&hdrs(&[("cookie", "hashu_operator=x")]));
        auth.logout_app(&hdrs(&[("authorization", "Bearer x")]));
        assert!(!auth.authed_bearer(&hdrs(&[("authorization", "Bearer x")])));
    }

    /// While a password check is running, others wait their turn; one that
    /// waits too long is told the server is busy, on both sign-in routes,
    /// and no session is made.
    #[tokio::test(start_paused = true)]
    async fn a_full_password_queue_answers_busy() {
        let hash = bcrypt::hash("hunter22", 4).unwrap();
        let auth = Arc::new(OperatorAuth::with_password_hash("operator", &hash).unwrap());
        let held = auth.login.as_ref().unwrap().checking.try_acquire().unwrap();
        assert_eq!(
            auth.login("c", "operator", "hunter22").await,
            LoginResult::Busy
        );
        let app = axum::Router::new()
            .route("/", axum::routing::get(|| async { "gui" }))
            .layer(axum::middleware::from_fn_with_state(auth.clone(), guard));
        let form = Request::builder()
            .method(Method::POST)
            .uri("/login")
            .header("sec-fetch-site", "same-origin")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("user=operator&password=hunter22"))
            .unwrap();
        let (st, h, _) = send(&app, form).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(h.get(header::SET_COOKIE).is_none());
        let json = Request::builder()
            .method(Method::POST)
            .uri("/api/session")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"user":"operator","password":"hunter22"}"#))
            .unwrap();
        let (st, _, body) = send(&app, json).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!body.contains("token"), "{body}");
        drop(held);
        // A busy answer is not a wrong password: no lockout.
        assert!(auth.login.as_ref().unwrap().recent_failures("c") == 0);
    }

    /// Wrong passwords count for the window only: once it has passed the
    /// client may try again, while recent ones still count.
    #[tokio::test]
    async fn the_lockout_ends_after_its_window() {
        let hash = bcrypt::hash("hunter22", 4).unwrap();
        let auth = OperatorAuth::with_password_hash("operator", &hash).unwrap();
        let l = auth.login.as_ref().unwrap();
        let long_ago = Instant::now() - FAILURE_WINDOW - Duration::from_secs(1);
        l.failures.lock().unwrap().insert(
            "old".into(),
            std::iter::repeat_n(long_ago, MAX_FAILURES).collect(),
        );
        assert!(matches!(
            auth.login("old", "operator", "hunter22").await,
            LoginResult::Ok(_)
        ));
        assert!(l.failures.lock().unwrap().get("old").is_none());
        // Mixed: the old ones drop, the recent ones stay.
        let mut q: VecDeque<Instant> = std::iter::repeat_n(long_ago, 3).collect();
        q.extend(std::iter::repeat_n(Instant::now(), MAX_FAILURES));
        l.failures.lock().unwrap().insert("new".into(), q);
        assert_eq!(
            auth.login("new", "operator", "hunter22").await,
            LoginResult::Limited
        );
        assert_eq!(l.recent_failures("new"), MAX_FAILURES);
    }

    /// An expired session cookie or a signed-out app token opens nothing.
    #[tokio::test]
    async fn expired_and_ended_sessions_are_refused() {
        let hash = bcrypt::hash("hunter22", 4).unwrap();
        let auth = OperatorAuth::with_password_hash("operator", &hash).unwrap();
        let l = auth.login.as_ref().unwrap();
        l.sessions
            .lock()
            .unwrap()
            .insert("stale".into(), Instant::now() - Duration::from_secs(1));
        assert!(!auth.authed(&hdrs(&[("cookie", "hashu_operator=stale")])));
        assert!(
            l.sessions.lock().unwrap().is_empty(),
            "expired sessions are dropped"
        );
        // An empty cookie value is not a session.
        assert!(!auth.authed(&hdrs(&[("cookie", "hashu_operator=")])));

        let LoginResult::Ok(token) = auth.login_app("c", "operator", "hunter22").await else {
            panic!("right password refused");
        };
        let bearer = format!("Bearer {token}");
        let h = hdrs(&[("authorization", &bearer)]);
        assert!(auth.authed(&h));
        // A bearer token is not a cookie session, and the reverse.
        assert!(!auth.authed(&hdrs(&[("cookie", &format!("hashu_operator={token}"))])));
        assert!(!auth.authed(&hdrs(&[("authorization", "Basic abc")])));
        assert!(!auth.authed(&hdrs(&[("authorization", "Bearer ")])));
        let app = app(auth);
        let out = Request::builder()
            .method(Method::DELETE)
            .uri("/api/session")
            .header(header::AUTHORIZATION, &bearer)
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, out).await.0, StatusCode::NO_CONTENT);
        let gui = Request::builder()
            .uri("/")
            .header(header::AUTHORIZATION, &bearer)
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, gui).await.0, StatusCode::UNAUTHORIZED);
    }

    /// The lockout is per client as the proxy in front reports it (Caddy
    /// overwrites `X-Forwarded-For`). Without such a proxy a client could
    /// pick a new address per guess, so the daemon must not be reached
    /// directly with login on; see the module docs.
    #[test]
    fn the_client_is_the_first_forwarded_address() {
        assert_eq!(
            client_of(&hdrs(&[("x-forwarded-for", " 9.9.9.9 , 1.1.1.1")]), None),
            "9.9.9.9"
        );
        assert_eq!(
            client_of(&hdrs(&[("x-forwarded-for", "")]), None),
            "unknown"
        );
        assert_eq!(client_of(&HeaderMap::new(), None), "unknown");
        // Behind Caddy (a private or loopback peer) the header names the
        // client; without one, the peer itself.
        let caddy = Some("172.18.0.5".parse().unwrap());
        let fwd = hdrs(&[("x-forwarded-for", "9.9.9.9")]);
        assert_eq!(client_of(&fwd, caddy), "9.9.9.9");
        assert_eq!(client_of(&HeaderMap::new(), caddy), "172.18.0.5");
        // A public peer reached the mine directly: its address counts,
        // whatever header it sends.
        let direct = Some("8.8.4.4".parse().unwrap());
        assert_eq!(client_of(&fwd, direct), "8.8.4.4");
    }
}
