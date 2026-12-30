//! A rig that can't be moved in place reconnects once and lands on the
//! redeemer's pool, instead of looping between it and the default pool.
//!
//! The redeemer's pool gives 4 bytes of extranonce2 (like Hashpool), too
//! few for the proxy's own 2 + 4, and the miner can't take
//! `mining.set_extranonce`. It also waits for the subscribe answer before
//! it authorizes, so the proxy can't tell who it is when it places it.
//!
//!     fake miner ⇄ hashu-relay ⇄ hashu-proxy ⇄ { default pool | redeemer pool }

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use hashu_core::redemption::{Redemption, RedemptionId, RedemptionLedger};
use hashu_proxy::home::HomeConfig;
use hashu_proxy::router::Router;
use hashu_proxy::stratum::{run_routed_listener_on, RECONNECT_METHOD};
use hashu_proxy::ProxyMetrics;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

const T: Duration = Duration::from_secs(10);
const H: &str = "1111111111111111111111111111111111111111111111111111111111111111";

/// `(pool, worker)` of each authorize a pool saw.
type Seen = mpsc::UnboundedSender<(&'static str, String)>;

/// A pool with its own extranonce; one job after authorize.
async fn fake_pool(name: &'static str, en1: &'static str, en2: u64, seen: Seen) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (sock, _) = l.accept().await.unwrap();
            let seen = seen.clone();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let v: Value = serde_json::from_str(&line).unwrap();
                    let id = v["id"].clone();
                    let mut out = Vec::new();
                    match v["method"].as_str().unwrap_or_default() {
                        "mining.subscribe" => out.push(json!({"id": id, "result": [[["mining.notify", "s"]], en1, en2], "error": null})),
                        "mining.authorize" => {
                            let _ = seen.send((name, v["params"][0].as_str().unwrap().into()));
                            out.push(json!({"id": id, "result": true, "error": null}));
                            out.push(json!({"id": null, "method": "mining.set_difficulty", "params": [1.0]}));
                            out.push(json!({"id": null, "method": "mining.notify", "params": [format!("{name}-job"), H, "01aa", "02bb", [], "20000000", "1d00ffff", "60000000", true]}));
                        }
                        _ if !id.is_null() => out.push(json!({"id": id, "result": true, "error": null})),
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
    lines: Lines<BufReader<OwnedReadHalf>>,
    w: OwnedWriteHalf,
}

impl Miner {
    /// Subscribe, wait for the answer, then authorize as one of Hashu's
    /// rigs and read through the first job. Returns the miner, the
    /// extranonce it was given and the job id.
    async fn connect(relay: &str) -> (Self, (String, u64), String) {
        let (r, w) = TcpStream::connect(relay).await.unwrap().into_split();
        let mut m = Miner {
            lines: BufReader::new(r).lines(),
            w,
        };
        m.send(json!({"id": 1, "method": "mining.subscribe", "params": ["rental/1.0"]}))
            .await;
        let sub = m.until(|v| v["id"] == 1).await;
        let en = (
            sub["result"][1].as_str().unwrap().to_string(),
            sub["result"][2].as_u64().unwrap(),
        );
        m.send(json!({"id": 2, "method": "mining.authorize", "params": ["rental1", "pw=op"]}))
            .await;
        let job = m.until(|v| v["method"] == "mining.notify").await;
        (m, en, job["params"][0].as_str().unwrap().into())
    }

    async fn send(&mut self, v: Value) {
        self.w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
    }

    async fn next(&mut self) -> Option<Value> {
        let l = timeout(T, self.lines.next_line())
            .await
            .expect("timed out reading from the relay")
            .ok()
            .flatten()?;
        let v: Value = serde_json::from_str(&l).unwrap();
        assert_ne!(
            v["method"], RECONNECT_METHOD,
            "relay passed it to the miner"
        );
        assert_ne!(v["method"], "mining.set_extranonce", "miner can't take it");
        Some(v)
    }

    async fn until(&mut self, f: impl Fn(&Value) -> bool) -> Value {
        loop {
            let v = self.next().await.expect("miner closed");
            if f(&v) {
                return v;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rig_that_cant_switch_in_place_reconnects_once_onto_the_redeemers_pool() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let (tx, mut seen) = mpsc::unbounded_channel();
    let default_pool = fake_pool("default", "d0d0d0d0", 8, tx.clone()).await;
    let redeemer = fake_pool("redeemer", "e1e2", 4, tx).await;
    let ledger = Arc::new(RedemptionLedger::new());
    let router = Arc::new(
        Router::new(default_pool, ledger.clone())
            .with_private_pools(true)
            // Only Hashu's own rigs are borrowed, so a rig not yet
            // identified is placed on the default pool.
            .with_home_pools(HomeConfig {
                operator_secret_sha256: Some(hashu_proxy::suppliers::secret_hash("op")),
                ..HomeConfig::off()
            }),
    );
    let metrics = Arc::new(ProxyMetrics::default());
    let daemon = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let daemon_addr = daemon.local_addr().unwrap().to_string();
    tokio::spawn(run_routed_listener_on(
        daemon,
        router.clone(),
        metrics.clone(),
        None,
        Duration::from_millis(20),
    ));
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = relay.local_addr().unwrap().to_string();
    tokio::spawn(hashu_relay::serve(
        relay,
        hashu_relay::Config::new(daemon_addr),
    ));

    let (mut m, en, job) = Miner::connect(&relay_addr).await;
    assert_eq!(en.1, 4, "proxy's own extranonce on the default pool");
    assert_eq!(job, "default-job");
    assert_eq!(seen.recv().await.unwrap().0, "default");

    // A redemption to the 4-byte pool: the proxy tries in place, can't,
    // and the relay lets the miner go instead of resuming it.
    ledger
        .open(Redemption::new(
            RedemptionId::from_bytes([9; 16]),
            1 << 30,
            format!("stratum+tcp://{redeemer}"),
            "alice.rig".into(),
        ))
        .unwrap();
    while m.next().await.is_some() {}
    assert_eq!(seen.recv().await.unwrap(), ("redeemer", "alice.rig".into()));

    // Its fresh connection starts on the redeemer's pool, with that
    // pool's own extranonce, and stays there.
    let (mut m, en, job) = Miner::connect(&relay_addr).await;
    assert_eq!(en, ("e1e2".into(), 4));
    assert_eq!(job, "redeemer-job");
    assert_eq!(seen.recv().await.unwrap(), ("redeemer", "alice.rig".into()));
    let quiet = timeout(Duration::from_millis(500), m.lines.next_line()).await;
    assert!(quiet.is_err(), "miner was closed again: {quiet:?}");
    assert!(seen.try_recv().is_err(), "no more pool sessions");
    assert_eq!(metrics.connections_accepted.load(Ordering::Relaxed), 2);
}
