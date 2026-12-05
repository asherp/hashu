//! `mindiff=N` in a miner's password: the miner never sees a difficulty
//! below N, the pool is asked to start there, and the pool's own higher
//! difficulty still reaches the miner unchanged.
//!
//! Topology (all on 127.0.0.1):
//!     fake miner ⇄ routed proxy ⇄ fake pool

use std::sync::Arc;
use std::time::Duration;

use hashu_core::redemption::RedemptionLedger;
use hashu_proxy::credit::{CreditContext, ShareCrediter};
use hashu_proxy::router::Router;
use hashu_proxy::stratum::run_routed_listener_on;
use hashu_proxy::ProxyMetrics;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

const T: Duration = Duration::from_secs(5);
const H: &str = "1111111111111111111111111111111111111111111111111111111111111111";
/// What the pool starts every connection at (Braiins Pool's default).
const POOL_START: f64 = 8192.0;
/// What the pool moves to after the first share.
const POOL_LATER: f64 = 2_097_152.0;

fn notify(job: &str) -> Value {
    json!({"id": null, "method": "mining.notify", "params": [
        job, H, "aabbccdd", "11223344", [], "20000000", "1d00ffff", "60000000", true
    ]})
}

/// A pool that starts at [`POOL_START`], raises to [`POOL_LATER`] after
/// the first share, and reports `(method, params)` of each authorize and
/// suggest_difficulty it receives.
async fn pool(seen: mpsc::UnboundedSender<(String, Value)>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = l.accept().await else {
                return;
            };
            let seen = seen.clone();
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
                    match method.as_str() {
                        "mining.subscribe" => out.push(
                            json!({"id": id, "result": [[["mining.notify", "s"]], "abcdef01", 8], "error": null}),
                        ),
                        "mining.authorize" => {
                            let _ = seen.send((method.clone(), v["params"].clone()));
                            out.push(json!({"id": id, "result": true, "error": null}));
                            out.push(json!({"id": null, "method": "mining.set_difficulty", "params": [POOL_START]}));
                            out.push(notify("job1"));
                        }
                        "mining.suggest_difficulty" => {
                            let _ = seen.send((method.clone(), v["params"].clone()));
                            out.push(json!({"id": id, "result": true, "error": null}));
                        }
                        "mining.submit" => {
                            out.push(json!({"id": id, "result": true, "error": null}));
                            out.push(json!({"id": null, "method": "mining.set_difficulty", "params": [POOL_LATER]}));
                            out.push(notify("job2"));
                        }
                        _ => {}
                    }
                    for o in out {
                        if w.write_all(format!("{o}\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    addr
}

struct Miner {
    r: BufReader<OwnedReadHalf>,
    w: OwnedWriteHalf,
}

impl Miner {
    async fn connect(proxy: &str, password: &str) -> Self {
        let (r, w) = TcpStream::connect(proxy).await.unwrap().into_split();
        let mut m = Miner {
            r: BufReader::new(r),
            w,
        };
        m.send(json!({"id": 1, "method": "mining.subscribe", "params": ["test/1.0"]}))
            .await;
        m.send(json!({"id": 2, "method": "mining.authorize", "params": ["nh.rig", password]}))
            .await;
        m
    }

    async fn send(&mut self, v: Value) {
        self.w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
    }

    async fn next(&mut self) -> Value {
        let mut s = String::new();
        timeout(T, self.r.read_line(&mut s))
            .await
            .expect("timed out reading from proxy")
            .unwrap();
        serde_json::from_str(s.trim()).unwrap()
    }

    /// Difficulties the miner is told, up to and including the next job.
    async fn difficulties_until_job(&mut self) -> Vec<f64> {
        let mut out = Vec::new();
        loop {
            let v = self.next().await;
            match v["method"].as_str() {
                Some("mining.set_difficulty") => out.push(v["params"][0].as_f64().unwrap()),
                Some("mining.notify") => return out,
                _ => {}
            }
        }
    }
}

async fn spawn_proxy(pool: String) -> String {
    let ledger = Arc::new(RedemptionLedger::new());
    let router = Arc::new(Router::new(pool, ledger.clone()));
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

async fn recv(rx: &mut mpsc::UnboundedReceiver<(String, Value)>) -> (String, Value) {
    timeout(T, rx.recv()).await.expect("pool event").unwrap()
}

#[tokio::test]
async fn mindiff_floors_the_miner_and_asks_the_pool_to_start_there() {
    let (tx, mut seen) = mpsc::unbounded_channel();
    let proxy = spawn_proxy(pool(tx).await).await;
    let mut m = Miner::connect(&proxy, "x,mindiff=1048576").await;

    // The pool sees d= instead of the proxy's option, then a suggestion
    // once it has answered the authorize.
    let (method, params) = recv(&mut seen).await;
    assert_eq!(method, "mining.authorize");
    assert_eq!(params[1], "d=1048576", "{params}");
    let (method, params) = recv(&mut seen).await;
    assert_eq!(method, "mining.suggest_difficulty");
    assert_eq!(params[0].as_f64(), Some(1_048_576.0));

    // The pool's 8,192 reaches the miner as the floor.
    assert_eq!(m.difficulties_until_job().await, vec![1_048_576.0]);

    // A share is valid at the pool's lower difficulty; once the pool
    // asks for more than the floor, the miner gets that unchanged.
    m.send(json!({"id": 9, "method": "mining.submit",
        "params": ["nh.rig", "job1", "00000000", "60000000", "00000001"]}))
        .await;
    assert_eq!(m.next().await["result"], true);
    assert_eq!(m.difficulties_until_job().await, vec![POOL_LATER]);
}

#[tokio::test]
async fn without_mindiff_the_pool_difficulty_passes_through() {
    let (tx, mut seen) = mpsc::unbounded_channel();
    let proxy = spawn_proxy(pool(tx).await).await;
    let mut m = Miner::connect(&proxy, "x").await;
    let (method, params) = recv(&mut seen).await;
    assert_eq!(method, "mining.authorize");
    assert_eq!(params[1], "x");
    assert_eq!(m.difficulties_until_job().await, vec![POOL_START]);
    // No suggestion was sent on the miner's behalf.
    assert!(seen.try_recv().is_err());
}
