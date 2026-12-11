//! `hashu mine`, the test miner, against a loopback pool: it subscribes,
//! authorizes, mines the pool's job at a tiny difficulty, submits shares
//! with the pool's extranonce, takes accepts and rejects, and exits with
//! an error once the pool hangs up.

use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::timeout;

const BIN: &str = env!("CARGO_BIN_EXE_hashu");
const H: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn mine(args: &[&str]) -> Command {
    let mut c = Command::new(BIN);
    c.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("RUST_LOG", "debug")
        // Coverage runs set these; keep them so the child writes its profile.
        .envs(
            std::env::vars()
                .filter(|(k, _)| k.starts_with("LLVM_PROFILE") || k.starts_with("CARGO_LLVM_COV")),
        )
        .arg("mine")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

#[tokio::test]
async fn mines_submits_and_stops_when_the_pool_hangs_up() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let child = mine(&[
        "--upstream",
        &format!("stratum+tcp://{addr}"),
        "--user",
        "bc1qtest.rig1",
        "--metrics-interval",
        "1",
    ])
    .spawn()
    .unwrap();

    let (sock, _) = timeout(Duration::from_secs(30), l.accept())
        .await
        .expect("miner connects")
        .unwrap();
    let (r, mut w) = sock.into_split();
    let mut lines = BufReader::new(r).lines();
    let mut submits = Vec::new();
    let started = std::time::Instant::now();
    while let Ok(Ok(Some(line))) = timeout(Duration::from_secs(30), lines.next_line()).await {
        let v: Value = serde_json::from_str(&line).unwrap();
        let id = v["id"].clone();
        let mut out = Vec::new();
        match v["method"].as_str().unwrap_or_default() {
            "mining.subscribe" => {
                out.push(json!({"id": id, "result": [[["mining.notify", "s"]], "abcdef01", 4], "error": null}))
            }
            "mining.authorize" => {
                assert_eq!(v["params"], json!(["bc1qtest.rig1", "x"]));
                out.push(json!({"id": id, "result": true, "error": null}));
                // Noise the miner skips over.
                out.push(json!({"id": null, "method": "client.show_message", "params": ["hi"]}));
                out.push(json!({"id": 77, "result": null}));
                out.push(json!({"id": null, "method": "mining.set_difficulty", "params": [1.0 / 65536.0]}));
                out.push(json!({"id": null, "method": "mining.notify", "params": [
                    "job1", H, "01000000010000", "ffffffff", [], "20000000", "1d00ffff", "60000000", true
                ]}));
            }
            "mining.submit" => {
                submits.push(v["params"].clone());
                // Accept the first, reject the second.
                out.push(if submits.len() == 1 {
                    json!({"id": id, "result": true, "error": null})
                } else {
                    json!({"id": id, "result": false, "error": [23, "low difficulty", null]})
                });
            }
            _ => {}
        }
        for o in out {
            w.write_all(format!("{o}\n").as_bytes()).await.unwrap();
        }
        if v["method"] == "mining.authorize" {
            w.write_all(b"not json\n").await.unwrap();
        }
        // Enough shares, and long enough for a metrics line.
        if submits.len() >= 3 && started.elapsed() > Duration::from_millis(1200) {
            break;
        }
    }
    assert!(submits.len() >= 3, "{submits:?}");
    let p = &submits[0];
    assert_eq!(p[0], "bc1qtest.rig1");
    assert_eq!(p[1], "job1");
    assert_eq!(p[2].as_str().unwrap().len(), 8, "4-byte extranonce2: {p}");
    assert_eq!(p[3], "60000000");
    drop(w);
    drop(lines);

    let out = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("upstream closed connection"), "{stderr}");
    assert!(stderr.contains("mining metrics"), "{stderr}");
    assert!(stderr.contains("share rejected by pool"), "{stderr}");
}

#[test]
fn upstream_needs_a_port() {
    let out = mine(&["--upstream", "stratum+tcp://pool.example", "--user", "u"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("must include a port"));
}

#[test]
fn unreachable_pool_is_an_error() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    let out = mine(&["--upstream", &addr.to_string(), "--user", "u"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("connect upstream"));
}

/// A pool that takes the connection but never answers the subscribe: the
/// miner gives up after five seconds.
#[tokio::test]
async fn a_silent_pool_is_an_error() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let child = mine(&["--upstream", &addr.to_string(), "--user", "u"])
        .spawn()
        .unwrap();
    let (_sock, _) = timeout(Duration::from_secs(30), l.accept())
        .await
        .expect("miner connects")
        .unwrap();
    let out = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no subscribe response"), "{stderr}");
}
