//! When the relay gives up on a miner, and how it bridges a daemon that
//! comes back changed. The daemon here is a scripted line server, so each
//! test picks what every connection does.
//!
//!     fake miner ⇄ hashu-relay ⇄ scripted daemon

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hashu_relay::{serve, Config, RECONNECT_METHOD, RESUME_METHOD};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

const T: Duration = Duration::from_secs(10);
const H: &str = "1111111111111111111111111111111111111111111111111111111111111111";

/// What one daemon connection does.
#[derive(Clone)]
struct Conn {
    en1: &'static str,
    mask: &'static str,
    authorize: bool,
    /// Close the socket as soon as it is accepted.
    drop_at_once: bool,
    /// Close right after sending the first job.
    close_after_job: bool,
    /// After the first job, ask the relay to let the miner reconnect
    /// (`hashu.reconnect`), then close.
    reconnect_after_job: bool,
}

const SERVE: Conn = Conn {
    en1: "aa000001",
    mask: "1fffe000",
    authorize: true,
    drop_at_once: false,
    close_after_job: false,
    reconnect_after_job: false,
};

struct Daemon {
    addr: String,
    /// Ends every live session (as a restart does).
    kill: watch::Sender<u32>,
    /// Lines each connection received, tagged with its number.
    seen: mpsc::UnboundedReceiver<(usize, Value)>,
}

/// Connection `n` (from 1) does `plan(n)`.
async fn daemon(plan: impl Fn(usize) -> Conn + Send + Sync + 'static) -> Daemon {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let (kill, killed) = watch::channel(0u32);
    let (tx, seen) = mpsc::unbounded_channel();
    let count = AtomicUsize::new(0);
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = l.accept().await else {
                return;
            };
            let n = count.fetch_add(1, Ordering::SeqCst) + 1;
            let c = plan(n);
            if c.drop_at_once {
                drop(sock);
                continue;
            }
            let (tx, mut killed) = (tx.clone(), killed.clone());
            killed.borrow_and_update();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut lines = BufReader::new(r).lines();
                loop {
                    let line = tokio::select! {
                        l = lines.next_line() => match l {
                            Ok(Some(l)) => l,
                            _ => return,
                        },
                        _ = killed.changed() => return,
                    };
                    let v: Value = serde_json::from_str(&line).unwrap();
                    let _ = tx.send((n, v.clone()));
                    let id = v["id"].clone();
                    let mut out = Vec::new();
                    let mut close = false;
                    match v["method"].as_str().unwrap_or_default() {
                        "mining.configure" => out.push(json!({"id": id, "result": {"version-rolling": true, "version-rolling.mask": c.mask}, "error": null})),
                        "mining.subscribe" => out.push(json!({"id": id, "result": [[["mining.notify", "s"]], c.en1, 8], "error": null})),
                        "mining.authorize" if !c.authorize => out.push(json!({"id": id, "result": false, "error": [24, "unknown worker", null]})),
                        "mining.authorize" => {
                            out.push(json!({"id": id, "result": true, "error": null}));
                            out.push(json!({"id": null, "method": "mining.set_difficulty", "params": [1.0]}));
                            out.push(json!({"id": null, "method": "mining.notify", "params": [format!("job{n}"), H, "01aa", "02bb", [], "20000000", "1d00ffff", "60000000", true]}));
                            if c.reconnect_after_job {
                                out.push(json!({"id": null, "method": RECONNECT_METHOD, "params": ["extranonce2 too small"]}));
                            }
                            close = c.close_after_job || c.reconnect_after_job;
                        }
                        _ if !id.is_null() => out.push(json!({"id": id, "result": true, "error": null})),
                        _ => {}
                    }
                    for o in out {
                        if w.write_all(format!("{o}\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    if close {
                        return;
                    }
                }
            });
        }
    });
    Daemon { addr, kill, seen }
}

impl Daemon {
    fn restart(&self) {
        self.kill.send_modify(|k| *k += 1);
    }
}

async fn relay(upstream: &str, hold: Duration) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let mut cfg = Config::new(upstream);
    cfg.hold = hold;
    cfg.handshake_timeout = Duration::from_secs(2);
    tokio::spawn(serve(l, cfg));
    addr
}

struct Miner {
    lines: Lines<BufReader<OwnedReadHalf>>,
    w: OwnedWriteHalf,
}

impl Miner {
    /// Configure, subscribe, (extranonce.subscribe,) authorize, and read
    /// through the first job.
    async fn connect(relay: &str, extranonce_subscribe: bool) -> Self {
        let (r, w) = TcpStream::connect(relay).await.unwrap().into_split();
        let mut m = Miner {
            lines: BufReader::new(r).lines(),
            w,
        };
        m.send(json!({"id": 1, "method": "mining.configure", "params": [["version-rolling"], {"version-rolling.mask": "ffffffff"}]})).await;
        m.send(json!({"id": 2, "method": "mining.subscribe", "params": ["test/1.0"]}))
            .await;
        if extranonce_subscribe {
            m.send(json!({"id": 3, "method": "mining.extranonce.subscribe", "params": []}))
                .await;
        }
        m.send(json!({"id": 4, "method": "mining.authorize", "params": ["miner.1", "x"]}))
            .await;
        m.until_job().await;
        m
    }

    async fn send(&mut self, v: Value) {
        self.w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
    }

    async fn next(&mut self) -> Option<Value> {
        timeout(T, self.lines.next_line())
            .await
            .expect("timed out reading from the relay")
            .ok()
            .flatten()
            .map(|l| serde_json::from_str(&l).unwrap())
    }

    /// Read until a job; returns its id.
    async fn until_job(&mut self) -> String {
        loop {
            let v = self.next().await.expect("relay closed the miner");
            if v["method"] == "mining.notify" {
                return v["params"][0].as_str().unwrap().to_string();
            }
        }
    }

    /// Read until the relay closes the connection.
    async fn wait_closed(&mut self) {
        while self.next().await.is_some() {}
    }
}

#[tokio::test]
async fn unreachable_daemon_closes_the_miner_after_the_hold() {
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = dead.local_addr().unwrap().to_string();
    drop(dead);
    let relay = relay(&addr, Duration::from_millis(600)).await;
    let (r, mut w) = TcpStream::connect(&relay).await.unwrap().into_split();
    w.write_all(b"{\"id\":1,\"method\":\"mining.subscribe\",\"params\":[]}\n")
        .await
        .unwrap();
    let mut lines = BufReader::new(r).lines();
    let end = timeout(T, lines.next_line()).await.expect("closed in time");
    assert!(matches!(end, Ok(None)), "{end:?}");
}

#[tokio::test]
async fn daemon_closing_before_setup_closes_the_miner() {
    let d = daemon(|_| SERVE).await;
    // The miner only subscribes, so its session isn't set up yet when
    // the daemon restarts.
    let relay = relay(&d.addr, Duration::from_secs(5)).await;
    let (r, mut w) = TcpStream::connect(&relay).await.unwrap().into_split();
    let mut m = Miner {
        lines: BufReader::new(r).lines(),
        w: {
            w.write_all(b"{\"id\":2,\"method\":\"mining.subscribe\",\"params\":[]}\n")
                .await
                .unwrap();
            w
        },
    };
    assert_eq!(m.next().await.unwrap()["id"], 2);
    d.restart();
    m.wait_closed().await;
}

/// The daemon comes back with another extranonce: a miner that took
/// `mining.extranonce.subscribe` is sent `mining.set_extranonce` and
/// carries on; one that didn't is closed.
#[tokio::test]
async fn extranonce_change_on_resume() {
    let d = daemon(|n| Conn {
        en1: if n == 1 { "aa000001" } else { "bb000002" },
        ..SERVE
    })
    .await;
    let relay = relay(&d.addr, Duration::from_secs(5)).await;
    let mut m = Miner::connect(&relay, true).await;
    d.restart();
    let set = loop {
        let v = m.next().await.expect("miner kept");
        if v["method"] == "mining.set_extranonce" {
            break v;
        }
    };
    assert_eq!(set["params"], json!(["bb000002", 8]));
    assert_eq!(m.until_job().await, "job2");
}

#[tokio::test]
async fn extranonce_change_closes_a_miner_without_set_extranonce() {
    let d = daemon(|n| Conn {
        en1: if n == 1 { "aa000001" } else { "bb000002" },
        ..SERVE
    })
    .await;
    let relay = relay(&d.addr, Duration::from_secs(5)).await;
    let mut m = Miner::connect(&relay, false).await;
    d.restart();
    m.wait_closed().await;
}

/// The daemon closes the session asking for a fresh connection: the
/// miner is closed, not resumed, even one that could take
/// `mining.set_extranonce`, and never sees the request.
#[tokio::test]
async fn reconnect_request_closes_the_miner_instead_of_resuming() {
    let mut d = daemon(|n| Conn {
        reconnect_after_job: n == 1,
        ..SERVE
    })
    .await;
    let relay = relay(&d.addr, Duration::from_secs(5)).await;
    let mut m = Miner::connect(&relay, true).await;
    while let Some(v) = m.next().await {
        assert_ne!(v["method"], RECONNECT_METHOD, "passed to the miner");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok((n, v)) = d.seen.try_recv() {
        assert_eq!(n, 1, "relay dialed the daemon again: {v}");
    }
}

/// A reconnect request that arrives while the relay replays a miner's
/// handshake (the resumed session is moved at once) closes the miner too.
#[tokio::test]
async fn reconnect_request_during_resume_closes_the_miner() {
    let d = daemon(|n| Conn {
        reconnect_after_job: n == 2,
        ..SERVE
    })
    .await;
    let relay = relay(&d.addr, Duration::from_secs(5)).await;
    let mut m = Miner::connect(&relay, true).await;
    d.restart();
    m.wait_closed().await;
}

#[tokio::test]
async fn mask_change_on_resume_closes_the_miner() {
    let d = daemon(|n| Conn {
        mask: if n == 1 { "1fffe000" } else { "00ffe000" },
        ..SERVE
    })
    .await;
    let relay = relay(&d.addr, Duration::from_secs(5)).await;
    let mut m = Miner::connect(&relay, true).await;
    d.restart();
    m.wait_closed().await;
}

#[tokio::test]
async fn refused_authorize_on_resume_closes_the_miner() {
    let d = daemon(|n| Conn {
        authorize: n == 1,
        ..SERVE
    })
    .await;
    let relay = relay(&d.addr, Duration::from_secs(5)).await;
    let mut m = Miner::connect(&relay, true).await;
    d.restart();
    m.wait_closed().await;
}

/// While the daemon is away the relay answers the miner itself (a submit
/// is stale, anything else is refused) and gives up after the hold.
#[tokio::test]
async fn miner_is_answered_while_the_daemon_is_away() {
    let d = daemon(|n| Conn {
        drop_at_once: n > 1,
        ..SERVE
    })
    .await;
    let relay = relay(&d.addr, Duration::from_secs(2)).await;
    let mut m = Miner::connect(&relay, true).await;
    d.restart();
    // Let the relay notice; every resume attempt is hung up on.
    tokio::time::sleep(Duration::from_millis(300)).await;
    m.send(json!({"id": 50, "method": "mining.submit", "params": ["miner.1", "job1", "0000000000000001", "60000000", "00000001"]})).await;
    m.send(json!({"id": 51, "method": "mining.suggest_difficulty", "params": [64]}))
        .await;
    m.send(json!({"id": null, "method": "mining.ping"})).await;
    let stale = m.next().await.unwrap();
    assert_eq!(stale["id"], 50, "{stale}");
    assert_eq!(stale["error"][0], 21);
    let refused = m.next().await.unwrap();
    assert_eq!(refused["id"], 51);
    assert_eq!(refused["error"][0], 20);
    m.wait_closed().await;
}

/// A daemon that ends every session right after setting it up: after a
/// handful of resumes the relay stops holding the miner.
#[tokio::test]
async fn flapping_daemon_closes_the_miner() {
    let mut d = daemon(|n| Conn {
        close_after_job: n > 1,
        ..SERVE
    })
    .await;
    let relay = relay(&d.addr, Duration::from_secs(5)).await;
    let mut m = Miner::connect(&relay, true).await;
    d.restart();
    m.wait_closed().await;
    // Each resume started with the resume line.
    let mut resumes = 0;
    while let Ok(Some((_, v))) = timeout(Duration::from_millis(200), d.seen.recv()).await {
        if v["method"] == RESUME_METHOD {
            resumes += 1;
        }
    }
    assert!(resumes >= 5, "{resumes} resumes");
}
