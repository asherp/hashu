//! Edge cases of the per-connection forwarder: pools that hang up or
//! change their extranonce, miners that leave early or must be refused,
//! and a switch back to a default pool that has gone away.
//!
//! Topology (all on 127.0.0.1):
//!     fake miner ⇄ routed proxy ⇄ fake pool(s)

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hashu_core::redemption::{Pauser, Redemption, RedemptionId, RedemptionLedger};
use hashu_proxy::credit::{CreditContext, ShareCrediter};
use hashu_proxy::home::{HomeConfig, REFUSE_NO_HOME};
use hashu_proxy::router::Router;
use hashu_proxy::stratum::{proxy_connection, run_routed_listener_on};
use hashu_proxy::ProxyMetrics;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

const T: Duration = Duration::from_secs(5);
const H: &str = "1111111111111111111111111111111111111111111111111111111111111111";

/// `(pool, method, worker)` for each authorize and submit a pool sees.
type Seen = (&'static str, String, String);

#[derive(Clone, Default)]
struct Pool {
    name: &'static str,
    en1: &'static str,
    /// Close the socket right after the authorize reply and first job.
    hang_up_after_job: bool,
    /// After the first job, send `mining.set_extranonce` with these
    /// params, then a second job.
    set_extranonce: Option<Value>,
    /// Serve this many connections, then close every later one at once.
    serve: Option<usize>,
}

/// Start `p` and report `(pool, method, worker)` for each authorize and
/// submit it sees.
async fn pool(p: Pool, seen: mpsc::UnboundedSender<Seen>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let conns = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = l.accept().await else {
                return;
            };
            if p.serve
                .is_some_and(|n| conns.fetch_add(1, Ordering::SeqCst) >= n)
            {
                drop(sock);
                continue;
            }
            let (p, seen) = (p.clone(), seen.clone());
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut br = BufReader::new(r);
                let mut line = String::new();
                while br.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let v: Value = serde_json::from_str(line.trim()).unwrap();
                    line.clear();
                    let id = v["id"].clone();
                    let method = v["method"].as_str().unwrap_or_default().to_string();
                    let mut out = Vec::new();
                    let mut hang_up = false;
                    match method.as_str() {
                        "mining.configure" => out.push(
                            json!({"id": id, "result": {"version-rolling": false}, "error": null}),
                        ),
                        "mining.subscribe" => out.push(
                            json!({"id": id, "result": [[["mining.notify", "s"]], p.en1, 8], "error": null}),
                        ),
                        "mining.authorize" | "mining.submit" => {
                            let worker = v["params"][0].as_str().unwrap_or_default().to_string();
                            let _ = seen.send((p.name, method.clone(), worker));
                            out.push(json!({"id": id, "result": true, "error": null}));
                            if method == "mining.authorize" {
                                out.push(json!({"id": null, "method": "mining.set_difficulty", "params": [1.0]}));
                                out.push(notify("job1"));
                                if let Some(params) = &p.set_extranonce {
                                    out.push(json!({"id": null, "method": "mining.set_extranonce", "params": params}));
                                    out.push(notify("job2"));
                                }
                                hang_up = p.hang_up_after_job;
                            }
                        }
                        _ => {}
                    }
                    for o in out {
                        if w.write_all(format!("{o}\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    if hang_up {
                        return;
                    }
                }
            });
        }
    });
    addr
}

fn notify(job: &str) -> Value {
    json!({"id": null, "method": "mining.notify", "params": [
        job, H, "aabbccdd", "11223344", [], "20000000", "1d00ffff", "60000000", true
    ]})
}

/// A port nothing listens on.
async fn dead_addr() -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap().to_string()
}

struct Miner {
    r: BufReader<OwnedReadHalf>,
    w: OwnedWriteHalf,
}

impl Miner {
    async fn open(proxy: &str) -> Self {
        let (r, w) = TcpStream::connect(proxy).await.unwrap().into_split();
        Miner {
            r: BufReader::new(r),
            w,
        }
    }

    /// Subscribe and authorize as `user`, and read through the first job.
    async fn connect(proxy: &str, user: &str) -> Self {
        let mut m = Self::open(proxy).await;
        m.handshake(user).await;
        while m.next().await.expect("pool reply")["method"] != "mining.notify" {}
        m
    }

    async fn handshake(&mut self, user: &str) {
        self.send(json!({"id": 1, "method": "mining.subscribe", "params": ["test/1.0"]}))
            .await;
        self.send(json!({"id": 2, "method": "mining.authorize", "params": [user, "x"]}))
            .await;
    }

    async fn send(&mut self, v: Value) {
        self.w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
    }

    /// The next line, or `None` once the proxy closes the connection.
    async fn next(&mut self) -> Option<Value> {
        let mut s = String::new();
        let n = timeout(T, self.r.read_line(&mut s))
            .await
            .expect("timed out reading from proxy")
            .unwrap_or(0);
        (n > 0).then(|| serde_json::from_str(s.trim()).unwrap())
    }

    /// Read until the proxy closes the connection.
    async fn wait_closed(&mut self) {
        while self.next().await.is_some() {}
    }
}

async fn spawn_proxy(router: Arc<Router>, ledger: Arc<RedemptionLedger>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let credit = CreditContext::new(Arc::new(ShareCrediter::new(ledger)), router.clone());
    tokio::spawn(run_routed_listener_on(
        l,
        router,
        Arc::new(ProxyMetrics::default()),
        Some(credit),
        Duration::from_millis(50),
    ));
    addr
}

fn channel() -> (mpsc::UnboundedSender<Seen>, mpsc::UnboundedReceiver<Seen>) {
    mpsc::unbounded_channel()
}

async fn recv<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
    timeout(T, rx.recv()).await.expect("pool event").unwrap()
}

#[tokio::test]
async fn pool_hanging_up_closes_the_miner() {
    let (tx, mut seen) = channel();
    let p = pool(
        Pool {
            name: "default",
            en1: "abcdef01",
            hang_up_after_job: true,
            ..Default::default()
        },
        tx,
    )
    .await;
    let ledger = Arc::new(RedemptionLedger::new());
    let proxy = spawn_proxy(
        Arc::new(
            Router::new(p, ledger.clone())
                // Test pools run on loopback.
                .with_private_pools(true),
        ),
        ledger,
    )
    .await;
    let mut m = Miner::connect(&proxy, "miner.1").await;
    assert_eq!(recv(&mut seen).await.1, "mining.authorize");
    m.wait_closed().await;
}

#[tokio::test]
async fn unreachable_default_pool_closes_the_miner() {
    let ledger = Arc::new(RedemptionLedger::new());
    let router = Arc::new(
        Router::new(dead_addr().await, ledger.clone())
            // Test pools run on loopback.
            .with_private_pools(true),
    );
    let proxy = spawn_proxy(router, ledger).await;
    let mut m = Miner::open(&proxy).await;
    m.handshake("miner.1").await;
    m.wait_closed().await;
}

#[tokio::test]
async fn unrouted_proxy_reports_an_unreachable_pool() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let _miner = TcpStream::connect(addr).await.unwrap();
    let (sock, _) = l.accept().await.unwrap();
    let err = proxy_connection(sock, &dead_addr().await, Arc::new(ProxyMetrics::default()))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("connect upstream"), "{err:#}");
}

/// A pool that changes its extranonce1 mid-session: the miner keeps the
/// proxy's extranonce and its shares are translated to the new one.
#[tokio::test]
async fn pool_extranonce_change_is_absorbed() {
    let (tx, mut seen) = channel();
    let p = pool(
        Pool {
            name: "default",
            en1: "abcdef01",
            set_extranonce: Some(json!(["12345678", 8])),
            ..Default::default()
        },
        tx,
    )
    .await;
    let ledger = Arc::new(RedemptionLedger::new());
    let proxy = spawn_proxy(
        Arc::new(
            Router::new(p, ledger.clone())
                // Test pools run on loopback.
                .with_private_pools(true),
        ),
        ledger,
    )
    .await;
    let mut m = Miner::connect(&proxy, "miner.1").await;
    // The set_extranonce is swallowed; the next thing the miner sees is
    // the pool's second job.
    let next = m.next().await.unwrap();
    assert_eq!(next["method"], "mining.notify", "{next}");
    assert_eq!(next["params"][0], "job2");
    m.send(json!({"id": 9, "method": "mining.submit",
        "params": ["miner.1", "job2", "00000000", "60000000", "00000001"]}))
        .await;
    assert_eq!(recv(&mut seen).await.1, "mining.authorize");
    let (_, method, _) = recv(&mut seen).await;
    assert_eq!(method, "mining.submit");
    assert_eq!(m.next().await.unwrap()["result"], true);
}

/// With home pools on, the proxy reads the authorize before placing a
/// miner. With no default pool, a miner naming no home pool is refused.
#[tokio::test]
async fn miner_with_nowhere_to_mine_is_refused() {
    let ledger = Arc::new(RedemptionLedger::new());
    let router = Arc::new(
        Router::new("", ledger.clone())
            // Test pools run on loopback.
            .with_private_pools(true)
            .with_home_pools(HomeConfig::default()),
    );
    let proxy = spawn_proxy(router, ledger).await;
    let mut m = Miner::open(&proxy).await;
    m.handshake("miner.1").await;
    let refusal = m.next().await.unwrap();
    assert_eq!(refusal["id"], 2, "{refusal}");
    assert_eq!(refusal["result"], false);
    assert_eq!(refusal["error"][1], REFUSE_NO_HOME);
    m.wait_closed().await;
}

/// A miner that hangs up before it authorizes is let go, and the
/// listener carries on serving the next one.
#[tokio::test]
async fn miner_leaving_before_authorize_is_let_go() {
    let (tx, mut seen) = channel();
    let p = pool(
        Pool {
            name: "default",
            en1: "abcdef01",
            ..Default::default()
        },
        tx,
    )
    .await;
    let ledger = Arc::new(RedemptionLedger::new());
    let router = Arc::new(
        Router::new(p, ledger.clone())
            // Test pools run on loopback.
            .with_private_pools(true)
            .with_home_pools(HomeConfig::default()),
    );
    let proxy = spawn_proxy(router, ledger).await;

    let mut early = Miner::open(&proxy).await;
    early
        .send(json!({"id": 1, "method": "mining.subscribe", "params": ["test/1.0"]}))
        .await;
    drop(early);

    let _m = Miner::connect(&proxy, "miner.1").await;
    assert_eq!(
        recv(&mut seen).await,
        ("default", "mining.authorize".into(), "miner.1".into())
    );
}

/// The miner was moved in place to a redeemer's pool; when the
/// redemption pauses, the way back is to the default pool. If that pool
/// is gone too, the miner can't stay on the paused redemption's pool:
/// the connection closes so the miner reconnects.
#[tokio::test]
async fn failed_switch_back_to_default_reconnects_the_miner() {
    let (tx, mut seen) = channel();
    let default_pool = pool(
        Pool {
            name: "default",
            en1: "abcdef01",
            serve: Some(1),
            ..Default::default()
        },
        tx.clone(),
    )
    .await;
    let redeemer = pool(
        Pool {
            name: "redeemer",
            en1: "0badcafe",
            ..Default::default()
        },
        tx,
    )
    .await;
    let ledger = Arc::new(RedemptionLedger::new());
    let router = Arc::new(
        Router::new(default_pool, ledger.clone())
            // Test pools run on loopback.
            .with_private_pools(true),
    );
    let proxy = spawn_proxy(router, ledger.clone()).await;
    let mut m = Miner::connect(&proxy, "miner.1").await;
    assert_eq!(recv(&mut seen).await.0, "default");

    let id = RedemptionId::from_bytes([9; 16]);
    ledger
        .open(Redemption::new(
            id,
            3_274,
            format!("stratum+tcp://{redeemer}"),
            "alice.rig".into(),
        ))
        .unwrap();
    assert_eq!(
        recv(&mut seen).await,
        ("redeemer", "mining.authorize".into(), "alice.rig".into())
    );
    // The cut-over: the redeemer's difficulty and job reach the miner.
    while m.next().await.expect("cut-over")["method"] != "mining.notify" {}

    assert!(ledger.pause(&id, Pauser::Redeemer).unwrap());
    m.wait_closed().await;
}
