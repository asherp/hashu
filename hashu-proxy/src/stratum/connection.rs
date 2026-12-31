//! Per-connection Stratum forwarder.
//!
//! Each accepted miner gets one of these. We open a connection to the
//! upstream pool (plain TCP, or TLS for a `tls://` upstream; see
//! [`crate::upstream`]) and run one event loop that forwards lines both
//! ways. Every line goes through [`super::observe::observe_line`] for
//! metrics and through the upstream's [`SessionState`] (typed parse +
//! share commitment).
//!
//! On every accepted share, the typed-parse path emits enough info to
//! reconstruct the 80-byte block header, which becomes the share's
//! evidence.
//!
//! With a [`CreditContext`], each accepted share is also credited to the
//! redemption the share was sent for (see [`crate::credit`]).
//!
//! ## Seamless switching
//!
//! A routed connection can be moved to another pool without closing the
//! miner's socket ([`Signal::Switch`]). The upstream session is a *leg*:
//!
//! 1. The proxy dials the new pool and replays the miner's handshake on
//!    it (`mining.configure`, `mining.subscribe`, `mining.authorize` with
//!    the route's worker), with proxy-owned request ids. The current leg
//!    keeps mining meanwhile. Once authorized, it asks the new pool for a
//!    starting difficulty sized from the miner's measured hashrate (see
//!    [`super::startdiff`]).
//! 2. Once the new pool has answered and sent a job, the proxy cuts over:
//!    it writes the new pool's difficulty and latest job (forced
//!    `clean_jobs = true`) to the miner. Extranonces are translated (see
//!    [`super::extranonce`]): miners get a small proxy-owned extranonce at
//!    subscribe, which fits into most pools' extranonce2 space. If it
//!    does not fit and the miner sent `mining.extranonce.subscribe`, the
//!    proxy sends `mining.set_extranonce` instead.
//! 3. The old leg drains for [`DRAIN_FOR`]: submits for its jobs still go
//!    to it (and credit its route), and their results reach the miner.
//!
//! If the switch can't work in place (miner not authorized yet, new
//! pool's extranonce2 too small, version-rolling mask not granted), the
//! connection closes and the miner reconnects onto the new route, as in
//! [`crate::router::SwitchMode::Reconnect`]. If the new pool is
//! unreachable the miner stays where it is and the router is told.

use std::collections::HashMap;
use std::future::pending;
use std::io;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::compact::target_bits_from_difficulty;
use super::extranonce::{
    rewrite_subscribe_result, set_extranonce_line, virtual_downstream, Extranonce, ExtranonceMap,
};
use super::header::{build_block_header, SubmitFields};
use super::observe::{observe_line, Direction, PendingSubmits};
use super::replay::{force_clean, JobGate, PoolLine};
use super::session::{submit_key, SessionEvent, SessionState, ShareKey};
use super::startdiff::{floor_set_difficulty, password_with_difficulty, WorkRate};
use crate::credit::{ConnectionId, CreditContext, ShareEvidence};
use crate::router::{Route, Router, Signal, SwitchMode, REJECT_LIMIT};
use crate::upstream::{dial, dial_reach, PoolStream};
use crate::ProxyMetrics;
use hashu_core::redemption::RedemptionId;

/// How long a seamless switch may take (dial + handshake + first job)
/// before it is abandoned and the miner stays where it is.
pub const SWITCH_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the previous pool stays connected after a switch, so shares
/// the miner found on its jobs still reach it.
pub const DRAIN_FOR: Duration = Duration::from_secs(5);

/// Request ids the proxy uses for its own handshake with a new pool.
/// Far above anything a miner counts up to, but within 32 bits: Braiins
/// Pool (and any pool that reads ids as `u32`) answers a larger id with
/// `"id": null` and refuses the request with error 19 `RequestWithNoId`,
/// so none of its replies would match and the switch would time out.
const ID_CONFIGURE: i64 = 734_000_001;
const ID_SUBSCRIBE: i64 = 734_000_002;
const ID_SUGGEST: i64 = 734_000_003;
const ID_AUTHORIZE: i64 = 734_000_004;
const ID_EXTRANONCE_SUBSCRIBE: i64 = 734_000_005;
const PROXY_IDS: [i64; 5] = [
    ID_CONFIGURE,
    ID_SUBSCRIBE,
    ID_SUGGEST,
    ID_AUTHORIZE,
    ID_EXTRANONCE_SUBSCRIBE,
];
const _: () = assert!(
    ID_EXTRANONCE_SUBSCRIBE <= u32::MAX as i64,
    "pool request ids must fit in 32 bits"
);

/// Run a single miner ⇄ pool proxy until either side disconnects. Shares
/// are counted but not credited to any redemption.
pub async fn proxy_connection(
    miner_socket: TcpStream,
    upstream_addr: &str,
    metrics: Arc<ProxyMetrics>,
) -> Result<()> {
    proxy_connection_with(
        miner_socket,
        upstream_addr,
        metrics,
        ConnectionId::next(),
        None,
    )
    .await
}

/// Like [`proxy_connection`], but with a listener-assigned id and, when
/// `credit` is set, crediting of accepted shares to the ledger (to
/// whatever `credit.binding` says the connection serves).
pub async fn proxy_connection_with(
    miner_socket: TcpStream,
    upstream_addr: &str,
    metrics: Arc<ProxyMetrics>,
    conn: ConnectionId,
    credit: Option<CreditContext>,
) -> Result<()> {
    let pool_socket = dial(upstream_addr)
        .await
        .with_context(|| format!("connect upstream {upstream_addr}"))?;
    let route = Route::Default {
        upstream: upstream_addr.to_string(),
        account: None,
    };
    let (_never, signal) = watch::channel(Signal::Stay);
    let ctx = Ctx {
        conn,
        credit,
        router: None,
        seamless: false,
        metrics,
    };
    let miner = MinerSide::new(miner_socket);
    relay(miner, Leg::new(route, pool_socket), signal, ctx).await
}

/// How long a new connection waits for the miner's `mining.authorize`
/// before the router places it. Bitaxe / ESP-Miner (and cgminer's
/// `--pool` defaults) send configure, subscribe and authorize back to
/// back, so the authorize is usually in within one round trip; firmware
/// that waits for the subscribe answer first is placed without it after
/// this long.
pub const AUTHORIZE_WAIT: Duration = Duration::from_secs(2);

/// The miner's half of a connection: its socket, plus any lines read
/// before the pool was dialed.
struct MinerSide {
    rx: mpsc::Receiver<Ev>,
    _reader: AbortOnDrop<()>,
    w: tokio::net::tcp::OwnedWriteHalf,
    /// Lines read before the pool was dialed, replayed first.
    prelude: Vec<String>,
    /// The miner closed while we were waiting.
    closed: Option<String>,
}

impl MinerSide {
    fn new(socket: TcpStream) -> Self {
        // `dial` already set TCP_NODELAY on the pool side.
        socket.set_nodelay(true).ok();
        let (r, w) = socket.into_split();
        let (rx, reader) = spawn_reader(r);
        Self {
            rx,
            _reader: reader,
            w,
            prelude: Vec::new(),
            closed: None,
        }
    }

    /// Read lines until the miner's `mining.authorize` arrives or `wait`
    /// passes; returns its params.
    async fn wait_for_authorize(&mut self, wait: Duration) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match tokio::time::timeout_at(deadline, self.rx.recv()).await {
                Ok(Some(Ev::Line(l))) => {
                    let v = parse(&l);
                    self.prelude.push(l);
                    if let Some(v) = v {
                        if v.get("method").and_then(Value::as_str) == Some("mining.authorize") {
                            return v.get("params").cloned();
                        }
                    }
                }
                Ok(Some(Ev::Closed(r))) => {
                    self.closed = Some(format!("miner {r}"));
                    return None;
                }
                Ok(None) => {
                    self.closed = Some("miner closed".into());
                    return None;
                }
                Err(_) => return None,
            }
        }
    }
}

/// Like [`proxy_connection_with`], but the [`Router`] picks the upstream:
/// the default pool, or a redeemer's pool while a redemption is active,
/// with the worker name rewritten to the redeemer's. When the router
/// re-routes the connection it is switched in place or closed (see the
/// module docs). ARCHITECTURE.md §4.2. Pass the router itself as the
/// [`CreditContext`] binding.
pub async fn proxy_routed_connection(
    miner_socket: TcpStream,
    router: Arc<Router>,
    metrics: Arc<ProxyMetrics>,
    conn: ConnectionId,
    credit: Option<CreditContext>,
) -> Result<()> {
    let mut miner = MinerSide::new(miner_socket);
    let authorize = if !router.wants_authorize() && !router.expects_reconnects() {
        None
    } else {
        miner.wait_for_authorize(AUTHORIZE_WAIT).await
    };
    if let Some(why) = miner.closed.take() {
        tracing::debug!(%conn, reason = %why, "miner left before it was placed");
        return Ok(());
    }
    if let Some(why) = authorize.as_ref().and_then(|p| router.refusal(p)) {
        let id = miner
            .prelude
            .last()
            .and_then(|l| parse(l))
            .and_then(|v| v.get("id").cloned())
            .unwrap_or(Value::Null);
        tracing::info!(%conn, user = ?authorize.as_ref().and_then(|p| p.get(0)), reason = %why, "refusing miner");
        let _ = miner.w.write_all(refusal_line(id, &why).as_bytes()).await;
        let _ = miner.w.flush().await;
        return Ok(());
    }
    // A relay's lines come first: where the miner is, and whether this
    // resumes it. Both help recognise a rig that was just closed.
    let mut resuming = false;
    for v in miner.prelude.iter().filter_map(|l| parse(l)) {
        match v.get("method").and_then(Value::as_str) {
            Some(PEER_METHOD) => {
                if let Some(ip) = peer_param(v.get("params")) {
                    router.peer(conn, ip, true);
                }
            }
            Some(RESUME_METHOD) => resuming = true,
            _ => {}
        }
    }
    let assignment = router.assign_resuming(conn, authorize.as_ref(), resuming);
    let result = async {
        let mut route = assignment.route;
        // A redeemer's pool that can't be dialed: try its fallback pools
        // in order, then the idle pool.
        let pool_socket = loop {
            match dial_reach(route.upstream(), router.reach_for(&route)).await {
                Ok(s) => break s,
                Err(e) if route.redemption_id().is_some() => {
                    tracing::warn!(
                        %conn,
                        upstream = route.upstream(),
                        error = %e,
                        "redeemer's pool unreachable; trying its next fallback pool, else the default pool",
                    );
                    route = router.fail_over(conn, &format!("can't connect: {e}"));
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("connect upstream {}", route.upstream()))
                }
            }
        };
        let ctx = Ctx {
            conn,
            credit,
            seamless: router.switch_mode() == SwitchMode::Seamless,
            router: Some(router.clone()),
            metrics,
        };
        relay(miner, Leg::new(route, pool_socket), assignment.signal, ctx).await
    }
    .await;
    router.release(conn);
    result
}

/// What a submit was sent for: the redemption, and which of its pools.
type Bound = (Option<RedemptionId>, Option<usize>);

/// Per-connection identity and hooks.
struct Ctx {
    conn: ConnectionId,
    credit: Option<CreditContext>,
    /// Set for routed connections: shares credit the route of the leg
    /// they were sent on, and switches report back here.
    router: Option<Arc<Router>>,
    /// Hand the miner a proxy-owned extranonce so later switches fit.
    seamless: bool,
    metrics: Arc<ProxyMetrics>,
}

impl Ctx {
    /// Redemption a submit sent on a leg with `route` is for, and which
    /// of its pools the leg is on (`None`: not known here).
    fn bound_for(&self, route: &Route) -> Bound {
        if self.router.is_some() {
            return match route.redemption_pool() {
                Some((id, pool)) => (Some(id), Some(pool)),
                None => (None, None),
            };
        }
        let id = self
            .credit
            .as_ref()
            .and_then(|c| c.binding.current(self.conn));
        (id, None)
    }
}

/// What the miner has told us, kept so the handshake can be replayed on
/// a new pool.
#[derive(Default)]
struct MinerFacts {
    subscribe_id: Option<i64>,
    subscribe_params: Option<Value>,
    configure_id: Option<i64>,
    configure_params: Option<Value>,
    /// Version-rolling mask the miner was granted.
    version_mask: Option<u32>,
    authorize_params: Option<Value>,
    authorize_id: Option<i64>,
    /// The first pool answered the miner's authorize.
    authorize_answered: bool,
    /// The first pool answered the miner's configure.
    configure_answered: bool,
    extranonce_subscribed: bool,
    suggest_difficulty: Option<Value>,
    /// Lowest difficulty to hand the miner (`mindiff=` in its password).
    min_difficulty: Option<f64>,
    /// Extranonce the miner is working with.
    downstream: Option<Extranonce>,
    /// Extranonce a Stratum relay asked to keep (see [`RESUME_METHOD`]).
    resume: Option<Extranonce>,
    /// The miner came through a Stratum relay (it sent [`PEER_METHOD`]).
    relayed: bool,
}

/// Sent by a Stratum relay (`hashu-relay`) before it replays a miner's
/// handshake on a new connection, e.g. after this daemon restarted:
/// `{"id":null,"method":"hashu.resume","params":["<extranonce1 hex>",
/// <extranonce2 size>, <unix ms the miner connected>]}` (the time is
/// optional; older relays leave it out). The proxy hands the miner that extranonce
/// again when the pool's extranonce2 can hold it, so the miner keeps
/// working without reconnecting. Never forwarded to a pool. Honouring it
/// is harmless: each miner connection has its own pool session.
pub const RESUME_METHOD: &str = "hashu.resume";

/// Sent by a Stratum relay (`hashu-relay`) as the first line of every
/// connection it makes for a miner:
/// `{"id":null,"method":"hashu.peer","params":["<miner IP address>"]}`.
/// The proxy records that address with the rig's session (the relay's
/// own address is all the TCP connection shows), believing it only on a
/// connection from a private network. Never forwarded to a pool.
pub const PEER_METHOD: &str = "hashu.peer";

/// Sent to a Stratum relay (`hashu-relay`) just before the proxy closes
/// a miner's connection so it reconnects onto another pool it can't be
/// moved to in place: `{"id":null,"method":"hashu.reconnect","params":
/// ["<why>"]}`. The relay then closes the miner instead of resuming it
/// on a new connection, which would hand it an extranonce it can't take.
/// Sent only on connections that came through a relay ([`PEER_METHOD`]).
/// Must match `hashu_relay::RECONNECT_METHOD`.
pub const RECONNECT_METHOD: &str = "hashu.reconnect";

/// The miner address a [`PEER_METHOD`] line gives.
fn peer_param(params: Option<&Value>) -> Option<std::net::IpAddr> {
    params?.as_array()?.first()?.as_str()?.trim().parse().ok()
}

/// When the miner first connected to the relay (Unix ms), the optional
/// third param of a [`RESUME_METHOD`] line.
fn resume_since(params: Option<&Value>) -> Option<u64> {
    params?.as_array()?.get(2)?.as_u64().filter(|&ms| ms > 0)
}

/// The extranonce a [`RESUME_METHOD`] line asks for.
fn resume_request(params: Option<&Value>) -> Option<Extranonce> {
    let p = params?.as_array()?;
    let en1 = hex::decode(p.first()?.as_str()?).ok()?;
    let en2_size = usize::try_from(p.get(1)?.as_u64()?).ok()?;
    if en1.is_empty() || en1.len() > 16 || en2_size == 0 || en2_size > 16 {
        return None;
    }
    Some(Extranonce { en1, en2_size })
}

enum Ev {
    Line(String),
    Closed(String),
}

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Read lines from `r` into a channel. The receiver is cancel-safe, so
/// the event loop can `select!` over several sockets.
fn spawn_reader<R>(r: R) -> (mpsc::Receiver<Ev>, AbortOnDrop<()>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(256);
    let task = tokio::spawn(async move {
        let mut br = BufReader::new(r);
        loop {
            let mut line = String::new();
            match br.read_line(&mut line).await {
                Ok(0) => {
                    let _ = tx.send(Ev::Closed("closed (EOF)".into())).await;
                    break;
                }
                Ok(_) => {
                    if tx.send(Ev::Line(line)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Ev::Closed(format!("side error: {e}"))).await;
                    break;
                }
            }
        }
    });
    (rx, AbortOnDrop(task))
}

/// One upstream session.
struct Leg {
    route: Route,
    w: WriteHalf<PoolStream>,
    rx: mpsc::Receiver<Ev>,
    _reader: AbortOnDrop<()>,
    session: SessionState,
    /// Extranonce translation, once the subscribe answer is in.
    map: Option<ExtranonceMap>,
    /// Redemption each in-flight `mining.submit` on this leg was sent
    /// for, keyed by request id.
    submits: HashMap<i64, Bound>,
    /// Shares rejected in a row since the last accepted one.
    reject_streak: u32,
    /// The pool's reason for the latest rejected share, if it gave one.
    last_reject: Option<String>,
    /// The latest shares this pool accepted on this session, so a rig's
    /// re-send of one is answered here instead of going back to the pool.
    accepted: std::collections::VecDeque<ShareKey>,
    /// When this session started or the pool last sent a clean job: for
    /// [`SETTLE_GRACE`] after it, late shares on old work don't count.
    settled_from: Instant,
    /// Appended to this pool's job ids in what the miner sees (and taken
    /// off its submits), when they would repeat ids the miner already
    /// holds from the previous leg. Set in [`Conn::cut_over`].
    job_tag: Option<String>,
}

impl Leg {
    fn new(route: Route, stream: PoolStream) -> Self {
        let (r, w) = tokio::io::split(stream);
        let (rx, reader) = spawn_reader(r);
        Self {
            route,
            w,
            rx,
            _reader: reader,
            session: SessionState::default(),
            map: None,
            submits: HashMap::new(),
            reject_streak: 0,
            last_reject: None,
            accepted: std::collections::VecDeque::new(),
            settled_from: Instant::now(),
            job_tag: None,
        }
    }

    /// This pool's job id for one the miner names, if it is one of this
    /// leg's jobs.
    fn pool_job<'a>(&self, miner_job: &'a str) -> Option<&'a str> {
        let id = match &self.job_tag {
            Some(t) => miner_job.strip_suffix(t.as_str())?,
            None => miner_job,
        };
        self.session.jobs.contains_key(id).then_some(id)
    }

    /// A pool line as the miner should see it, as far as job ids go.
    fn miner_job_line(&self, line: &str) -> Option<String> {
        tag_job_id(line, self.job_tag.as_deref()?)
    }

    async fn send(&mut self, line: &str) -> io::Result<()> {
        self.w.write_all(line.as_bytes()).await?;
        self.w.flush().await
    }

    /// `line` (a miner's submit) re-sends a share this pool already
    /// accepted on this session.
    fn is_resend(&self, line: &str) -> bool {
        if self.accepted.is_empty() {
            return false;
        }
        let up = self.upstream_line(line);
        parse(&up)
            .and_then(|v| {
                v.get("params")
                    .and_then(Value::as_array)
                    .and_then(|p| submit_key(p))
            })
            .is_some_and(|k| self.accepted.contains(&k))
    }

    /// A miner line as this leg's pool should see it: redeemer's worker
    /// name, upstream extranonce2.
    fn upstream_line(&self, line: &str) -> String {
        let line = self
            .route
            .rewrite_miner_line(line)
            .unwrap_or_else(|| line.to_string());
        let line = self
            .job_tag
            .as_deref()
            .and_then(|t| untag_job_id(&line, t))
            .unwrap_or(line);
        match &self.map {
            Some(m) => m.patch_submit(&line).unwrap_or(line),
            None => line,
        }
    }

    /// Track a submit (already in upstream form) sent on this leg.
    fn note_submit(&mut self, line: &str, ctx: &Ctx) {
        if let SessionEvent::SubmitOpened(id) = self.session.ingest(line, Direction::M2P) {
            if ctx.credit.is_some() {
                let bound = ctx.bound_for(&self.route);
                self.submits.insert(id, bound);
            }
        }
    }

    /// Feed a line from this leg's pool to its session; on an accepted
    /// share, rebuild its header and credit the redemption the share was
    /// sent for (which also appends it to that redemption's tree). Returns an accepted share's difficulty.
    fn ingest_pool(&mut self, line: &str, ctx: &Ctx) -> Option<f64> {
        if is_clean_notify(line) {
            self.settled_from = Instant::now();
        }
        self.session.try_absorb_subscribe_response(line);
        match self.session.ingest(line, Direction::P2M) {
            SessionEvent::SubmitRejected {
                id,
                submit,
                job,
                extranonce1,
                reason,
            } => {
                let (bound, _pool) = self.submits.remove(&id).unwrap_or_default();
                // A duplicate is work the pool already credited (rigs
                // such as the BG02 re-send shares they missed the answer
                // to after a reconnect): no sign the pool refuses work, so
                // it neither counts toward nor breaks the streak.
                if counts_toward_failover(reason.as_deref(), self.settled_from.elapsed()) {
                    self.reject_streak = self.reject_streak.saturating_add(1);
                    self.last_reject.clone_from(&reason);
                }
                if let (Some(credit), Some(rid)) = (&ctx.credit, bound) {
                    // Kept for the redeemer's wallet; never credited.
                    let header = match (job, extranonce1) {
                        (Some(job), Some(en1)) => {
                            let fields = SubmitFields {
                                extranonce2: submit.extranonce2.clone(),
                                ntime: submit.ntime,
                                nonce: submit.nonce,
                                version_mask: submit.version_mask,
                            };
                            build_block_header(job.as_ref(), &en1, &fields).to_vec()
                        }
                        _ => Vec::new(),
                    };
                    credit.crediter.audit().reject(
                        rid,
                        header,
                        submit
                            .difficulty_at_submit
                            .map(target_bits_from_difficulty)
                            .unwrap_or(0x1d00_ffff),
                        submit.ntime,
                        reason,
                    );
                }
                None
            }
            SessionEvent::SubmitAccepted {
                id,
                submit,
                job,
                extranonce1,
            } => {
                let fields = SubmitFields {
                    extranonce2: submit.extranonce2.clone(),
                    ntime: submit.ntime,
                    nonce: submit.nonce,
                    version_mask: submit.version_mask,
                };
                let header = build_block_header(job.as_ref(), &extranonce1, &fields);
                // The pool may hold a share on an older job to that job's
                // (lower) difficulty: credit and record the difficulty the
                // header actually meets, so the leaf checks out and no
                // share is credited above its work.
                let share_difficulty = submit.proven_difficulty(&header).or_else(|| {
                    let d = submit.fallback_difficulty();
                    if d.is_some() {
                        tracing::warn!(
                            job = %submit.job_id,
                            at_submit = ?submit.difficulty_at_submit,
                            at_job = ?submit.job_difficulty,
                            "accepted share's rebuilt header meets neither difficulty"
                        );
                    }
                    d
                });
                let target_bits = match share_difficulty {
                    Some(d) => target_bits_from_difficulty(d),
                    None => 0x1d00_ffff,
                };
                let evidence = ShareEvidence {
                    preimage: header.to_vec(),
                    target_bits,
                    ntime: submit.ntime,
                    sent_ms: submit.submitted_ms,
                    rig_hashrate_hs: None,
                };
                ctx.metrics.shares_committed.fetch_add(1, Ordering::Relaxed);
                let difficulty =
                    share_difficulty.unwrap_or(crate::credit::DEFAULT_SHARE_DIFFICULTY);
                ctx.metrics.add_accepted_work(difficulty);
                // Credit only shares that made it into the commitment
                // tree, so every credited hash has a leaf behind it
                // (§4.7.2).
                self.reject_streak = 0;
                if self.accepted.len() == ACCEPTED_KEPT {
                    self.accepted.pop_front();
                }
                self.accepted.push_back(submit.key());
                let (bound, pool) = self.submits.remove(&id).unwrap_or_default();
                if let Some(credit) = &ctx.credit {
                    credit.credit_accepted_on(
                        ctx.conn,
                        bound,
                        pool,
                        share_difficulty,
                        evidence,
                        &ctx.metrics,
                    );
                }
                Some(difficulty)
            }
            _ => {
                // A response the session could not turn into a leaf (e.g.
                // the proxy missed the job's `mining.notify`) still
                // settles the submit; drop its binding.
                if !self.submits.is_empty() {
                    if let Some(id) = response_id(line) {
                        self.submits.remove(&id);
                    }
                }
                None
            }
        }
    }
}

/// The previous leg after a switch, kept until `until`.
struct Drain {
    leg: Leg,
    until: Instant,
}

/// A new pool being brought up behind the miner.
/// What to do with a pool's `mining.set_extranonce`.
#[derive(Debug, PartialEq, Eq)]
enum SetExtranonce {
    /// Remapped onto the miner's extranonce: not passed on.
    Translated,
    /// Passed on: the miner follows it (or it changes nothing).
    Forward,
    /// The miner didn't announce `mining.extranonce.subscribe` and the
    /// new extranonce can't be remapped: end the session.
    Unfollowable,
}

/// `line` (a `mining.notify`) with `tag` appended to its job id.
fn tag_job_id(line: &str, tag: &str) -> Option<String> {
    let mut v = parse(line)?;
    if v.get("method").and_then(Value::as_str) != Some("mining.notify") {
        return None;
    }
    let id = v.get_mut("params")?.as_array_mut()?.get_mut(0)?;
    *id = Value::String(format!("{}{tag}", id.as_str()?));
    Some(format!("{v}\n"))
}

/// `line` (a miner's `mining.submit`) with `tag` taken off its job id.
fn untag_job_id(line: &str, tag: &str) -> Option<String> {
    let mut v = parse(line)?;
    if v.get("method").and_then(Value::as_str) != Some("mining.submit") {
        return None;
    }
    let id = v.get_mut("params")?.as_array_mut()?.get_mut(1)?;
    let bare = id.as_str()?.strip_suffix(tag)?.to_string();
    *id = Value::String(bare);
    Some(format!("{v}\n"))
}

/// `mining.extranonce.subscribe` with the proxy's own id. Sent to every
/// pool once authorized: the proxy remaps a changed extranonce onto the
/// miner's (or passes it on to a miner that asked, or ends the session),
/// so it can always say it supports `mining.set_extranonce`. Pools built
/// on the Stratum V2 reference translator close an SV1 session that never
/// sent it when their upstream prefix changes. A pool that doesn't know
/// the method answers with an error, which is ignored.
fn extranonce_subscribe_line() -> String {
    format!(
        "{}\n",
        json!({"id": ID_EXTRANONCE_SUBSCRIBE, "method": "mining.extranonce.subscribe", "params": []})
    )
}

struct Handshake {
    leg: Leg,
    need_configure: bool,
    /// `Some(mask)` once `mining.configure` is answered.
    configured: Option<Option<u32>>,
    subscribed: bool,
    authorized: bool,
    difficulty: Option<String>,
    notify: Option<String>,
    /// `mining.suggest_difficulty` params to send once authorized.
    suggest: Option<Value>,
    /// The starting difficulty the proxy asked the pool for, if any.
    hint: Option<u64>,
}

enum Stage {
    Dialing(AbortOnDrop<io::Result<PoolStream>>),
    Handshake(Box<Handshake>),
}

struct Switch {
    target: Route,
    started: Instant,
    deadline: Instant,
    stage: Stage,
}

enum SwitchEv {
    Dialed(io::Result<PoolStream>),
    Line(Ev),
    TimedOut,
}

enum Progress {
    Pending,
    Ready,
    Failed(String),
}

/// Why a switch didn't happen.
enum SwitchFail {
    /// New pool unreachable, refused us, or too slow: stay put.
    Pool(String),
    /// The miner can't be moved in place: reconnect it instead.
    Incompatible(String),
}

async fn switch_event(sw: &mut Option<Switch>) -> SwitchEv {
    let Some(sw) = sw.as_mut() else {
        return pending().await;
    };
    let deadline = tokio::time::sleep_until(sw.deadline.into());
    match &mut sw.stage {
        Stage::Dialing(h) => tokio::select! {
            r = &mut h.0 => SwitchEv::Dialed(r.unwrap_or_else(|e| Err(io::Error::other(e)))),
            _ = deadline => SwitchEv::TimedOut,
        },
        Stage::Handshake(hs) => tokio::select! {
            ev = hs.leg.rx.recv() => SwitchEv::Line(ev.unwrap_or(Ev::Closed("closed".into()))),
            _ = deadline => SwitchEv::TimedOut,
        },
    }
}

enum DrainEv {
    Line(String),
    Done,
}

async fn drain_event(d: &mut Option<Drain>) -> DrainEv {
    let Some(d) = d.as_mut() else {
        return pending().await;
    };
    tokio::select! {
        ev = d.leg.rx.recv() => match ev {
            Some(Ev::Line(l)) => DrainEv::Line(l),
            _ => DrainEv::Done,
        },
        _ = tokio::time::sleep_until(d.until.into()) => DrainEv::Done,
    }
}

struct Conn {
    ctx: Ctx,
    cur: Leg,
    old: Option<Drain>,
    switch: Option<Switch>,
    miner: MinerFacts,
    gate: JobGate,
    pending: PendingSubmits,
    mw: tokio::net::tcp::OwnedWriteHalf,
    /// The miner's hashrate, from accepted shares on any leg: sizes the
    /// starting difficulty asked of the next pool.
    work: WorkRate,
    /// Job tags handed out so far (see [`Leg::job_tag`]).
    job_tags: u16,
}

/// Forward lines between the miner and its current pool until either
/// side closes or the router kicks the connection, switching pools in
/// place when told to.
async fn relay(
    miner: MinerSide,
    first: Leg,
    mut signal: watch::Receiver<Signal>,
    ctx: Ctx,
) -> Result<()> {
    let MinerSide {
        rx: mut miner_rx,
        _reader: _miner_reader,
        w: mw,
        prelude,
        ..
    } = miner;
    let mut c = Conn {
        ctx,
        cur: first,
        old: None,
        switch: None,
        miner: MinerFacts::default(),
        gate: JobGate::default(),
        pending: PendingSubmits::default(),
        mw,
        work: WorkRate::new(Instant::now()),
        job_tags: 0,
    };
    let mut signal_live = true;

    let started = Instant::now();
    let mut early_close = None;
    for l in &prelude {
        if let Err(e) = c.on_miner_line(l).await {
            early_close = Some(format!("pool side error: {e}"));
            break;
        }
    }
    let closed_by: String = loop {
        if let Some(why) = early_close.take() {
            break why;
        }
        tokio::select! {
            ev = miner_rx.recv() => match ev {
                Some(Ev::Line(l)) => {
                    if let Err(e) = c.on_miner_line(&l).await {
                        break format!("pool side error: {e}");
                    }
                }
                Some(Ev::Closed(r)) => break format!("miner {r}"),
                None => break "miner closed".into(),
            },
            ev = c.cur.rx.recv() => match ev {
                Some(Ev::Line(l)) => {
                    if let Err(e) = c.on_pool_line(&l).await {
                        break format!("miner side error: {e}");
                    }
                }
                // An ordinary disconnect: retried (see Router::pool_dropped).
                Some(Ev::Closed(r)) => {
                    c.report_pool_dropped(&format!("pool {r}"));
                    break format!("pool {r}");
                }
                None => {
                    c.report_pool_dropped("pool closed");
                    break "pool closed".into();
                }
            },
            ev = drain_event(&mut c.old) => match ev {
                DrainEv::Line(l) => {
                    if let Err(e) = c.on_old_line(&l).await {
                        break format!("miner side error: {e}");
                    }
                }
                DrainEv::Done => {
                    if let Some(d) = c.old.take() {
                        tracing::debug!(conn = %c.ctx.conn, upstream = d.leg.route.upstream(), "previous pool released");
                    }
                }
            },
            ev = switch_event(&mut c.switch) => {
                if let Some(reason) = c.on_switch_event(ev).await {
                    break reason;
                }
            },
            r = signal.changed(), if signal_live => {
                if r.is_err() {
                    signal_live = false;
                    continue;
                }
                let sig = signal.borrow_and_update().clone();
                match sig {
                    Signal::Stay => {}
                    Signal::Kick => {
                        tracing::info!(
                            conn = %c.ctx.conn,
                            redemption = ?c.cur.route.redemption_id().map(|i| i.to_string()),
                            "route changed; closing miner connection so it reconnects",
                        );
                        break "router kick".into();
                    }
                    Signal::Switch(target) => {
                        if let Err(why) = c.begin_switch(target.clone()) {
                            break c.reconnect_to(&target, &why).await;
                        }
                    }
                }
            },
        }
    };
    tracing::info!(
        conn = %c.ctx.conn,
        upstream = c.cur.route.upstream(),
        closed_by = %closed_by,
        after_ms = started.elapsed().as_millis() as u64,
        "connection closing",
    );

    Ok(())
}

/// Accepted shares a leg remembers for [`Leg::is_resend`].
const ACCEPTED_KEPT: usize = 64;

/// After a new pool session or a clean job, how long a rig's late shares
/// on the old work (stale, unknown job, below a raised difficulty) are
/// expected and don't count toward [`REJECT_LIMIT`].
const SETTLE_GRACE: Duration = Duration::from_secs(10);

/// Whether a reject with `reason`, `since` the session started or the
/// last clean job, is a sign the pool refuses the work: not a duplicate
/// (work it already took), and not late work on an old job inside
/// [`SETTLE_GRACE`].
fn counts_toward_failover(reason: Option<&str>, since: Duration) -> bool {
    !is_duplicate_reject(reason) && !(since < SETTLE_GRACE && is_late_work_reject(reason))
}

/// A reject any rig sends a few of right after a reconnect, switch or new
/// block: stale / job not found (error 21) or low difficulty (23).
fn is_late_work_reject(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| {
        let r = r.trim().to_ascii_lowercase();
        r == "[21]"
            || r == "[23]"
            || [
                "stale",
                "job not found",
                "unknown job",
                "low difficulty",
                "above target",
            ]
            .iter()
            .any(|w| r.contains(w))
    })
}

/// A pool's `mining.notify` with clean_jobs set.
fn is_clean_notify(line: &str) -> bool {
    parse(line).is_some_and(|v| {
        v.get("method").and_then(Value::as_str) == Some("mining.notify")
            && v.get("params")
                .and_then(|p| p.get(8))
                .and_then(Value::as_bool)
                == Some(true)
    })
}

/// A pool's "duplicate share" answer (stratum error 22, or its text).
fn is_duplicate_reject(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| {
        let r = r.trim();
        r == "[22]" || r.to_ascii_lowercase().contains("duplicate")
    })
}

/// Why a pool that rejected [`REJECT_LIMIT`] shares in a row was dropped,
/// with the pool's own words for the last one when it gave any.
fn reject_streak_reason(last: Option<&str>) -> String {
    match last.map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) => format!("{REJECT_LIMIT} shares rejected in a row ({r})"),
        None => format!("{REJECT_LIMIT} shares rejected in a row"),
    }
}

impl Conn {
    /// The current pool failed while serving a redemption: let the router
    /// fail it over to the redemption's next pool.
    fn report_pool_failed(&self, why: &str) {
        if let Some(r) = &self.ctx.router {
            r.pool_failed(self.ctx.conn, &self.cur.route, why);
        }
    }

    /// The current pool closed the session: retried before it is marked
    /// down (see [`Router::pool_dropped`]).
    fn report_pool_dropped(&self, why: &str) {
        if let Some(r) = &self.ctx.router {
            r.pool_dropped(self.ctx.conn, &self.cur.route, why);
        }
    }

    async fn write_miner(&mut self, lines: &[String]) -> io::Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        for l in lines {
            let floored = self
                .miner
                .min_difficulty
                .and_then(|f| floor_set_difficulty(l, f));
            let l = floored.as_deref().unwrap_or(l);
            self.mw.write_all(l.as_bytes()).await?;
        }
        self.mw.flush().await
    }

    async fn on_miner_line(&mut self, line: &str) -> io::Result<()> {
        let v = parse(line);
        // A rig re-sending a share the pool already took (a Magic Miner
        // BG02 does after a reconnect): answer it here, so the pool never
        // sees the duplicate and counts it against the connection.
        if v.as_ref()
            .and_then(|v| v.get("method"))
            .and_then(Value::as_str)
            == Some("mining.submit")
            && self.cur.is_resend(line)
        {
            let id = v
                .as_ref()
                .and_then(|v| v.get("id"))
                .cloned()
                .unwrap_or(Value::Null);
            tracing::info!(conn = %self.ctx.conn, ?id, "rig re-sent a share the pool already accepted; answered here");
            let l = json!({"id": id, "result": true, "error": null});
            self.mw.write_all(format!("{l}\n").as_bytes()).await?;
            return self.mw.flush().await;
        }
        observe_line(line, Direction::M2P, &self.pending, &self.ctx.metrics);
        let method = v
            .as_ref()
            .and_then(|v| v.get("method"))
            .and_then(Value::as_str);
        let id = v.as_ref().and_then(|v| v.get("id")).and_then(Value::as_i64);
        let params = v.as_ref().and_then(|v| v.get("params")).cloned();
        let m = &mut self.miner;
        match method {
            Some(PEER_METHOD) => {
                m.relayed = true;
                if let (Some(router), Some(ip)) = (&self.ctx.router, peer_param(params.as_ref())) {
                    router.peer(self.ctx.conn, ip, true);
                }
                return Ok(()); // for this proxy only
            }
            Some(RESUME_METHOD) => {
                m.resume = resume_request(params.as_ref());
                // The miner's own connection carries on: its session too.
                if let Some(router) = &self.ctx.router {
                    router.resumed(self.ctx.conn, resume_since(params.as_ref()));
                }
                tracing::info!(conn = %self.ctx.conn, extranonce = ?m.resume.as_ref().map(|e| hex::encode(&e.en1)), "relay resuming a miner's session");
                return Ok(()); // for this proxy only
            }
            Some("mining.subscribe") if m.subscribe_id.is_none() => {
                m.subscribe_id = id;
                m.subscribe_params = params;
            }
            Some("mining.configure") if m.configure_id.is_none() => {
                m.configure_id = id;
                m.configure_params = params;
            }
            Some("mining.authorize") if m.authorize_params.is_none() => {
                // Placed before its authorize arrived: let the router
                // learn who it is now.
                if let (Some(router), Some(p)) = (&self.ctx.router, &params) {
                    if let Some(why) = router.refusal(p) {
                        let id = v
                            .as_ref()
                            .and_then(|v| v.get("id"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let line = refusal_line(id, &why);
                        self.mw.write_all(line.as_bytes()).await?;
                        self.mw.flush().await?;
                        return Err(io::Error::other(format!("refused miner: {why}")));
                    }
                    router.identify(self.ctx.conn, p);
                }
                m.min_difficulty = params
                    .as_ref()
                    .and_then(|p| p.get(1))
                    .and_then(Value::as_str)
                    .and_then(crate::home::min_difficulty);
                m.authorize_params = params;
                m.authorize_id = id;
            }
            Some("mining.extranonce.subscribe") => m.extranonce_subscribed = true,
            Some("mining.suggest_difficulty") => m.suggest_difficulty = params,
            _ => {}
        }
        self.gate.on_miner_line(line);

        if method == Some("mining.submit") {
            // A share for one of the previous pool's jobs goes there.
            let job = v
                .as_ref()
                .and_then(|v| v.get("params"))
                .and_then(|p| p.get(1))
                .and_then(Value::as_str);
            let to_old = match (&self.old, job) {
                (Some(d), Some(j)) => self.cur.pool_job(j).is_none() && d.leg.pool_job(j).is_some(),
                _ => false,
            };
            if to_old {
                let d = self.old.as_mut().expect("checked above");
                let out = d.leg.upstream_line(line);
                d.leg.note_submit(&out, &self.ctx);
                if d.leg.send(&out).await.is_err() {
                    self.old = None;
                }
                return Ok(());
            }
            let out = self.cur.upstream_line(line);
            self.cur.note_submit(&out, &self.ctx);
            return self.cur.send(&out).await;
        }
        let out = self.cur.upstream_line(line);
        self.cur.send(&out).await
    }

    async fn on_pool_line(&mut self, line: &str) -> io::Result<()> {
        observe_line(line, Direction::P2M, &self.pending, &self.ctx.metrics);
        if let Some(d) = self.cur.ingest_pool(line, &self.ctx) {
            self.work.accepted(Instant::now(), d);
        }
        if self.cur.reject_streak == REJECT_LIMIT {
            self.report_pool_failed(&reject_streak_reason(self.cur.last_reject.as_deref()));
        }
        let v = parse(line);
        let method = v
            .as_ref()
            .and_then(|v| v.get("method"))
            .and_then(Value::as_str);
        let id = v.as_ref().and_then(|v| v.get("id")).and_then(Value::as_i64);
        let mut out = line.to_string();
        // An answer to the miner's own handshake. A miner that is itself a
        // Hashu proxy (a redemption whose pool is another Hashu mine) uses
        // the same handshake ids as ours, so this is checked before those
        // answers are dropped as ours.
        let answers_miner = method.is_none()
            && id.is_some()
            && ((id == self.miner.authorize_id && !self.miner.authorize_answered)
                || (id == self.miner.subscribe_id && self.miner.downstream.is_none())
                || (id == self.miner.configure_id && !self.miner.configure_answered));
        if method.is_none() && id.is_some() && id == self.miner.configure_id {
            self.miner.configure_answered = true;
        }
        if method.is_none()
            && id.is_some()
            && id == self.miner.authorize_id
            && !self.miner.authorize_answered
        {
            self.miner.authorize_answered = true;
            let ok = v.as_ref().and_then(|v| v.get("result")) == Some(&Value::Bool(true));
            if !ok {
                self.report_pool_failed("authorize refused");
            } else {
                if let Some(f) = self.miner.min_difficulty {
                    // Ask the pool to start at the miner's floor, so it
                    // credits shares at what they are worth sooner. Sent
                    // after the authorize result: ckpool ignores it before.
                    let l = json!({"id": ID_SUGGEST, "method": "mining.suggest_difficulty", "params": [f]});
                    self.cur.send(&format!("{l}\n")).await?;
                }
                // The proxy can follow a changed extranonce itself, so
                // say so even when the miner didn't (see
                // `extranonce_subscribe_line`).
                if !self.miner.extranonce_subscribed {
                    self.cur.send(&extranonce_subscribe_line()).await?;
                }
            }
        }

        if method.is_none() {
            if !answers_miner && id.is_some_and(|i| PROXY_IDS.contains(&i)) {
                return Ok(()); // late answer to our own handshake
            }
            if id.is_some() && id == self.miner.subscribe_id && self.miner.downstream.is_none() {
                if let Some(l) = self.on_first_subscribe_result(line) {
                    out = l;
                }
            }
            if id.is_some() && id == self.miner.configure_id {
                self.miner.version_mask = v.as_ref().and_then(granted_version_mask);
            }
        }
        match method {
            Some("client.reconnect") => {
                // A pool must not send the rig away from the mine: a
                // redeemer's pool could send it to any host, or back to a
                // Hashu mine. The rig stays; if the pool then closes the
                // session, the router handles it like any drop.
                tracing::warn!(conn = %self.ctx.conn, upstream = self.cur.route.upstream(), "pool asked the rig to reconnect elsewhere; not passed on");
                return Ok(());
            }
            Some("mining.set_extranonce") => match self.on_pool_set_extranonce() {
                SetExtranonce::Translated => return Ok(()), // the miner keeps its own
                SetExtranonce::Forward => {}
                SetExtranonce::Unfollowable => {
                    // What the pool would have done had the proxy not
                    // announced support: end the session, so the miner
                    // comes back on a fresh one instead of hashing with
                    // an extranonce the pool no longer takes.
                    return Err(io::Error::other(
                        "pool changed the extranonce; the miner can't follow it",
                    ));
                }
            },
            Some("mining.notify") => {
                if let Some(l) = self.cur.map.as_ref().and_then(|m| m.patch_notify(line)) {
                    out = l;
                }
                if let Some(l) = self.cur.miner_job_line(&out) {
                    out = l;
                }
            }
            _ => {}
        }
        let lines = match self.gate.on_pool_line(&out) {
            PoolLine::Write(lines) => lines,
            PoolLine::Held => {
                tracing::debug!(conn = %self.ctx.conn, "holding pool message until authorize result");
                Vec::new()
            }
        };
        self.write_miner(&lines).await
    }

    /// The first pool answered the miner's subscribe: decide what
    /// extranonce the miner sees. Returns the rewritten answer, if any.
    fn on_first_subscribe_result(&mut self, line: &str) -> Option<String> {
        let up = Extranonce {
            en1: self.cur.session.extranonce1.clone()?,
            en2_size: self.cur.session.extranonce2_size?,
        };
        // A relay resuming a miner's session: give back the extranonce it
        // already works with, if this pool's extranonce2 can hold it.
        let resumed = self.miner.resume.take().and_then(|want| {
            let l = rewrite_subscribe_result(line, &want)?;
            Some((ExtranonceMap::new(up.clone(), want)?, l))
        });
        let virt = if resumed.is_some() {
            resumed
        } else if self.ctx.seamless {
            virtual_downstream(&up, self.ctx.conn.0 as u16).and_then(|d| {
                let l = rewrite_subscribe_result(line, &d)?;
                Some((ExtranonceMap::new(up.clone(), d)?, l))
            })
        } else {
            None
        };
        let (map, out) = match virt {
            Some((m, l)) => (m, Some(l)),
            None => (ExtranonceMap::identity(up), None),
        };
        if self.ctx.seamless {
            tracing::info!(
                conn = %self.ctx.conn,
                pool_en1_len = map.upstream().en1.len(),
                pool_en2_size = map.upstream().en2_size,
                miner_en2_size = map.downstream().en2_size,
                translated = !map.is_identity(),
                "miner subscribed",
            );
        }
        self.miner.downstream = Some(map.downstream().clone());
        self.cur.map = Some(map);
        out
    }

    /// The current pool changed its extranonce. Returns true if the
    /// change was absorbed by translation (don't forward it).
    fn on_pool_set_extranonce(&mut self) -> SetExtranonce {
        let (Some(down), Some(en1), Some(en2_size)) = (
            self.miner.downstream.clone(),
            self.cur.session.extranonce1.clone(),
            self.cur.session.extranonce2_size,
        ) else {
            return SetExtranonce::Forward;
        };
        let up = Extranonce { en1, en2_size };
        match ExtranonceMap::new(up.clone(), down.clone()) {
            Some(m) if !m.is_identity() => {
                self.cur.map = Some(m);
                SetExtranonce::Translated
            }
            _ if up != down && !self.miner.extranonce_subscribed => SetExtranonce::Unfollowable,
            _ => {
                self.cur.map = Some(ExtranonceMap::identity(up.clone()));
                self.miner.downstream = Some(up);
                SetExtranonce::Forward
            }
        }
    }

    async fn on_old_line(&mut self, line: &str) -> io::Result<()> {
        observe_line(line, Direction::P2M, &self.pending, &self.ctx.metrics);
        let Some(d) = self.old.as_mut() else {
            return Ok(());
        };
        if let Some(diff) = d.leg.ingest_pool(line, &self.ctx) {
            self.work.accepted(Instant::now(), diff);
        }
        // Only answers to submits get through; its work is stale.
        let is_response = parse(line).is_some_and(|v| v.get("method").is_none_or(Value::is_null));
        let ours = response_id(line).is_some_and(|i| PROXY_IDS.contains(&i));
        if is_response && !ours {
            self.write_miner(&[terminated(line)]).await?;
        }
        Ok(())
    }

    /// Start moving to `target`. `Err` means it can't be done in place.
    fn begin_switch(&mut self, target: Route) -> Result<(), String> {
        if !self.gate.is_open() || self.miner.downstream.is_none() || self.cur.map.is_none() {
            return Err("miner not authorized yet".into());
        }
        if target == self.cur.route {
            self.switch = None;
            if let Some(r) = &self.ctx.router {
                r.switched(self.ctx.conn, target);
            }
            return Ok(());
        }
        let upstream = target.upstream().to_string();
        let reach = self
            .ctx
            .router
            .as_ref()
            .map_or(crate::upstream::Reach::Any, |r| r.reach_for(&target));
        let task = tokio::spawn(async move { dial_reach(&upstream, reach).await });
        let now = Instant::now();
        // Replaces (and aborts) any switch already in progress.
        self.switch = Some(Switch {
            target,
            started: now,
            deadline: now + SWITCH_TIMEOUT,
            stage: Stage::Dialing(AbortOnDrop(task)),
        });
        Ok(())
    }

    /// Advance the switch in progress. `Some(reason)` closes the
    /// connection.
    async fn on_switch_event(&mut self, ev: SwitchEv) -> Option<String> {
        let progress = match ev {
            SwitchEv::TimedOut => Progress::Failed(format!("no job within {SWITCH_TIMEOUT:?}")),
            SwitchEv::Dialed(Err(e)) => Progress::Failed(format!("dial: {e}")),
            SwitchEv::Dialed(Ok(stream)) => self.start_handshake(stream).await,
            SwitchEv::Line(Ev::Closed(r)) => Progress::Failed(format!("pool {r}")),
            SwitchEv::Line(Ev::Line(l)) => self.on_handshake_line(&l).await,
        };
        let fail = match progress {
            Progress::Pending => return None,
            Progress::Failed(why) => SwitchFail::Pool(why),
            Progress::Ready => {
                self.report_start_difficulty();
                match self.cut_over().await {
                    Ok(()) => return None,
                    Err(f) => f,
                }
            }
        };
        let sw = self.switch.take()?;
        match fail {
            SwitchFail::Pool(why) => {
                tracing::warn!(
                    conn = %self.ctx.conn,
                    upstream = sw.target.upstream(),
                    reason = %why,
                    "switch to new pool failed; miner stays on current pool",
                );
                if let Some(r) = &self.ctx.router {
                    r.switch_failed(self.ctx.conn, &sw.target, &why);
                }
                // Leaving the default pool can wait; leaving a finished
                // redemption can't, so if even the default pool failed,
                // reconnect.
                if sw.target.redemption_id().is_none() {
                    return Some(format!("router kick (default pool switch failed: {why})"));
                }
                None
            }
            SwitchFail::Incompatible(why) => Some(self.reconnect_to(&sw.target, &why).await),
        }
    }

    /// The move to `target` can't be made in place: have the router place
    /// the miner there when it reconnects, tell a relay in front of it to
    /// let it reconnect rather than resume it ([`RECONNECT_METHOD`]), and
    /// return the reason the connection closes.
    async fn reconnect_to(&mut self, target: &Route, why: &str) -> String {
        tracing::info!(conn = %self.ctx.conn, reason = %why, "can't switch in place; closing miner connection so it reconnects");
        if let Some(r) = &self.ctx.router {
            r.reconnecting_to(self.ctx.conn, target);
        }
        if self.miner.relayed {
            let line = json!({"id": null, "method": RECONNECT_METHOD, "params": [why]});
            let _ = self.write_miner(&[terminated(&line.to_string())]).await;
        }
        format!("router kick ({why})")
    }

    async fn start_handshake(&mut self, stream: PoolStream) -> Progress {
        let Some(sw) = self.switch.as_mut() else {
            return Progress::Pending;
        };
        let mut leg = Leg::new(sw.target.clone(), stream);
        let m = &self.miner;
        let mut lines = Vec::new();
        if let Some(p) = &m.configure_params {
            lines.push(json!({"id": ID_CONFIGURE, "method": "mining.configure", "params": p}));
        }
        // Only the user agent: a session id would be the old pool's.
        let ua: Vec<Value> = m
            .subscribe_params
            .as_ref()
            .and_then(|p| p.get(0))
            .cloned()
            .into_iter()
            .collect();
        lines.push(json!({"id": ID_SUBSCRIBE, "method": "mining.subscribe", "params": ua}));
        // Start the new pool near the miner's measured difficulty (see
        // [`super::startdiff`]); without an estimate yet, pass on the
        // miner's own suggestion.
        let measured = self.work.start_difficulty(Instant::now());
        let floor = m.min_difficulty.map(|f| f.ceil() as u64);
        let start = match (measured, floor) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let suggest = start
            .map(|d| json!([d]))
            .or_else(|| m.suggest_difficulty.clone());
        let auth = match sw.target.credentials() {
            Some((worker_name, worker_password)) => match start {
                Some(d) => json!([worker_name, password_with_difficulty(worker_password, d)]),
                None => json!([worker_name, worker_password]),
            },
            None => m
                .authorize_params
                .as_ref()
                .map(|p| sw.target.passthrough_authorize(p))
                .unwrap_or_else(|| json!([])),
        };
        lines.push(json!({"id": ID_AUTHORIZE, "method": "mining.authorize", "params": auth}));
        for l in lines {
            if let Err(e) = leg.send(&format!("{l}\n")).await {
                return Progress::Failed(format!("write: {e}"));
            }
        }
        sw.stage = Stage::Handshake(Box::new(Handshake {
            leg,
            need_configure: m.configure_params.is_some(),
            configured: None,
            subscribed: false,
            authorized: false,
            difficulty: None,
            notify: None,
            suggest,
            hint: start,
        }));
        Progress::Pending
    }

    async fn on_handshake_line(&mut self, line: &str) -> Progress {
        let Some(Switch {
            stage: Stage::Handshake(hs),
            ..
        }) = self.switch.as_mut()
        else {
            return Progress::Pending;
        };
        if let Some(d) = hs.leg.ingest_pool(line, &self.ctx) {
            self.work.accepted(Instant::now(), d);
        }
        let Some(v) = parse(line) else {
            return Progress::Pending;
        };
        match v.get("method").and_then(Value::as_str) {
            Some("mining.set_difficulty") => hs.difficulty = Some(terminated(line)),
            Some("mining.notify") => hs.notify = Some(terminated(line)),
            Some(_) => {}
            // A refusal with no id can't be matched to a request, and a
            // pool that answers this way (Braiins: error 19,
            // `RequestWithNoId`) sends no job afterwards, so fail now
            // rather than waiting out the timeout.
            // Once authorized, only the optional requests sent after it
            // (suggest_difficulty, extranonce.subscribe) can be refused,
            // and a pool that doesn't know them may answer that way.
            None if !hs.authorized
                && v.get("id").is_none_or(Value::is_null)
                && v.get("error").is_some_and(|e| !e.is_null()) =>
            {
                return Progress::Failed(format!(
                    "pool refused a handshake request: {}",
                    v["error"]
                ));
            }
            None => match v.get("id").and_then(Value::as_i64) {
                Some(ID_CONFIGURE) => hs.configured = Some(granted_version_mask(&v)),
                Some(ID_SUBSCRIBE) => {
                    if !v.get("result").is_some_and(Value::is_array) {
                        return Progress::Failed("subscribe refused".into());
                    }
                    hs.subscribed = true;
                }
                Some(ID_AUTHORIZE) => {
                    if v.get("result").and_then(Value::as_bool) != Some(true) {
                        let err = v.get("error").cloned().unwrap_or(Value::Null);
                        return Progress::Failed(format!("authorize refused: {err}"));
                    }
                    hs.authorized = true;
                    // After authorize: ckpool ignores a suggestion from a
                    // client that isn't authorized yet.
                    if let Some(p) = hs.suggest.take() {
                        let l = json!({"id": ID_SUGGEST, "method": "mining.suggest_difficulty", "params": p});
                        if let Err(e) = hs.leg.send(&format!("{l}\n")).await {
                            return Progress::Failed(format!("write: {e}"));
                        }
                    }
                    if let Err(e) = hs.leg.send(&extranonce_subscribe_line()).await {
                        return Progress::Failed(format!("write: {e}"));
                    }
                }
                _ => {}
            },
        }
        let ready = hs.subscribed
            && hs.authorized
            && hs.notify.is_some()
            && (!hs.need_configure || hs.configured.is_some());
        if ready {
            Progress::Ready
        } else {
            Progress::Pending
        }
    }

    /// The new pool is ready: hand the miner its work and make it the
    /// current leg.
    /// Tell the router whether the pool just switched to started near the
    /// difficulty the proxy asked for (see [`Router::start_difficulty`]).
    fn report_start_difficulty(&self) {
        let Some(Switch {
            target,
            stage: Stage::Handshake(hs),
            ..
        }) = self.switch.as_ref()
        else {
            return;
        };
        let (Some(hint), Some(r)) = (hs.hint, &self.ctx.router) else {
            return;
        };
        let pool = hs
            .difficulty
            .as_deref()
            .and_then(parse)
            .and_then(|v| v.get("params")?.get(0)?.as_f64());
        if let Some(d) = pool {
            r.start_difficulty(self.ctx.conn, target, hint, d);
        }
    }

    async fn cut_over(&mut self) -> Result<(), SwitchFail> {
        let incompatible = SwitchFail::Incompatible;
        let Some(Switch {
            stage: Stage::Handshake(hs),
            ..
        }) = self.switch.as_ref()
        else {
            return Ok(());
        };
        let down = self
            .miner
            .downstream
            .clone()
            .ok_or_else(|| incompatible("miner not subscribed".into()))?;
        let (Some(en1), Some(en2_size)) = (
            hs.leg.session.extranonce1.clone(),
            hs.leg.session.extranonce2_size,
        ) else {
            return Err(SwitchFail::Pool("no extranonce in subscribe answer".into()));
        };
        let up = Extranonce { en1, en2_size };
        if let Some(mask) = self.miner.version_mask.filter(|m| *m != 0) {
            let granted = hs.configured.flatten().unwrap_or(0);
            if mask & !granted != 0 {
                return Err(incompatible(format!(
                    "new pool grants version-rolling mask {granted:08x}, miner uses {mask:08x}"
                )));
            }
        }
        let mut lines = Vec::new();
        let map = match ExtranonceMap::new(up.clone(), down.clone()) {
            Some(m) => m,
            None if self.miner.extranonce_subscribed => {
                lines.push(set_extranonce_line(&up));
                ExtranonceMap::identity(up.clone())
            }
            None => {
                return Err(incompatible(format!(
                    "new pool's extranonce2 is {en2_size} bytes, miner needs {}",
                    down.width()
                )))
            }
        };

        let Some(Switch {
            target,
            started,
            stage: Stage::Handshake(hs),
            ..
        }) = self.switch.take()
        else {
            unreachable!("checked above");
        };
        let mut hs = *hs;
        if let Some(d) = hs.difficulty.take() {
            lines.push(d);
        }
        let notify = hs.notify.take().expect("ready implies a job");
        // Two sessions on one pool (Hashpool hands every session the same
        // job ids) would give the miner the same job id twice; many rigs
        // ignore a notify for a job id they hold and go on hashing the old
        // session's work, which the new session rejects. Tag this leg's
        // ids so the miner sees new ones, and late shares on the old ids
        // still reach the old leg.
        if hs
            .leg
            .session
            .jobs
            .keys()
            .any(|j| self.cur.pool_job(j).is_some())
        {
            self.job_tags = self.job_tags.wrapping_add(1).max(1);
            hs.leg.job_tag = Some(format!("{:04x}", self.job_tags));
        }
        let notify = map.patch_notify(&notify).unwrap_or(notify);
        let notify = hs.leg.miner_job_line(&notify).unwrap_or(notify);
        lines.push(force_clean(&notify).unwrap_or(notify));

        self.miner.downstream = Some(map.downstream().clone());
        hs.leg.map = Some(map);
        let prev = std::mem::replace(&mut self.cur, hs.leg);
        self.old = Some(Drain {
            leg: prev,
            until: Instant::now() + DRAIN_FOR,
        });
        if let Some(r) = &self.ctx.router {
            r.switched(self.ctx.conn, target.clone());
        }
        tracing::info!(
            conn = %self.ctx.conn,
            redemption = ?target.redemption_id().map(|i| i.to_string()),
            upstream = target.upstream(),
            from = self.old.as_ref().map(|d| d.leg.route.upstream()).unwrap_or_default(),
            switch_ms = started.elapsed().as_millis() as u64,
            "switched pool without reconnecting the miner",
        );
        // A failed write here surfaces on the next miner write; the leg
        // swap has happened either way.
        if let Err(e) = self.write_miner(&lines).await {
            tracing::warn!(conn = %self.ctx.conn, error = %e, "writing new pool's job to miner");
        }
        Ok(())
    }
}

/// `version-rolling.mask` a `mining.configure` answer grants, if any.
fn granted_version_mask(v: &Value) -> Option<u32> {
    let r = v.get("result")?;
    if r.get("version-rolling").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    u32::from_str_radix(r.get("version-rolling.mask")?.as_str()?, 16).ok()
}

/// The authorize answer for a refused miner (Stratum error 24,
/// unauthorized worker).
fn refusal_line(id: Value, why: &str) -> String {
    format!(
        "{}\n",
        json!({"id": id, "result": false, "error": [24, why, null]})
    )
}

fn parse(line: &str) -> Option<Value> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    serde_json::from_str(t).ok()
}

fn terminated(line: &str) -> String {
    let mut l = line.trim_end_matches(['\r', '\n']).to_string();
    l.push('\n');
    l
}

/// `id` of a Stratum response line (one with no `method`).
fn response_id(line: &str) -> Option<i64> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    if v.get("method").is_some_and(|m| !m.is_null()) {
        return None;
    }
    v.get("id").and_then(|x| x.as_i64())
}

#[cfg(test)]
mod tests {
    #[test]
    fn late_work_rejects_count_only_after_the_grace() {
        use super::{counts_toward_failover as counts, SETTLE_GRACE};
        use std::time::Duration;
        let early = Duration::from_secs(2);
        let late = SETTLE_GRACE + Duration::from_secs(1);
        for r in [
            "Stale share",
            "Job not found",
            "[21]",
            "Low difficulty share",
            "[23]",
        ] {
            assert!(!counts(Some(r), early), "{r} early");
            assert!(counts(Some(r), late), "{r} late");
        }
        // Duplicates never count; other reasons always do.
        assert!(!counts(Some("duplicate share"), late));
        assert!(counts(Some("unauthorized worker"), early));
        assert!(counts(None, early));
    }

    #[test]
    fn clean_notifies_are_spotted() {
        assert!(super::is_clean_notify(
            r#"{"id":null,"method":"mining.notify","params":["j","p","c1","c2",[],"v","b","t",true]}"#
        ));
        assert!(!super::is_clean_notify(
            r#"{"id":null,"method":"mining.notify","params":["j","p","c1","c2",[],"v","b","t",false]}"#
        ));
        assert!(!super::is_clean_notify(r#"{"id":1,"result":true}"#));
    }

    #[test]
    fn job_tags_go_on_notifies_and_off_submits() {
        use super::{tag_job_id, untag_job_id};
        use serde_json::Value;
        let n = r#"{"id":null,"method":"mining.notify","params":["j1","p","c1","c2",[],"v","b","t",true]}"#;
        let tagged: Value = serde_json::from_str(&tag_job_id(n, "0001").unwrap()).unwrap();
        assert_eq!(tagged["params"][0], "j10001");
        assert_eq!(tagged["params"][8], true);
        assert!(tag_job_id(r#"{"id":1,"result":true}"#, "0001").is_none());

        let sub = r#"{"id":5,"method":"mining.submit","params":["w","j10001","00","t","n"]}"#;
        let bare: Value = serde_json::from_str(&untag_job_id(sub, "0001").unwrap()).unwrap();
        assert_eq!(bare["params"][1], "j1");
        // Another leg's id, or not a submit: left alone.
        let other = r#"{"id":5,"method":"mining.submit","params":["w","j1","00","t","n"]}"#;
        assert!(untag_job_id(other, "0001").is_none());
        assert!(untag_job_id(n, "0001").is_none());
    }

    #[test]
    fn duplicates_are_told_apart() {
        use super::is_duplicate_reject as dup;
        assert!(dup(Some("duplicate share")));
        assert!(dup(Some("Duplicate share")));
        assert!(dup(Some(" [22] ")));
        assert!(!dup(Some("Stale share")));
        assert!(!dup(Some("[21]")));
        assert!(!dup(None));
    }

    #[test]
    fn reject_streak_reason_quotes_the_pool() {
        assert_eq!(
            super::reject_streak_reason(Some("Stale share")),
            "10 shares rejected in a row (Stale share)"
        );
        assert_eq!(
            super::reject_streak_reason(Some("  ")),
            "10 shares rejected in a row"
        );
        assert_eq!(
            super::reject_streak_reason(None),
            "10 shares rejected in a row"
        );
    }
}
