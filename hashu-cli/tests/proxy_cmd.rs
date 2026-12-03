//! `hashu proxy run` in process: its settings checks, and a miner going
//! through it to a loopback pool while the control API reports it.

use std::net::SocketAddr;
use std::time::Duration;

use hashu_cli::proxy::{self, HomePoolArgs, ProxyAction, ProxyCmd, RunArgs};
use hashu_proxy::router::SwitchMode;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

const T: Duration = Duration::from_secs(10);
const H: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn home() -> HomePoolArgs {
    HomePoolArgs {
        home_solo_upstream: "off".into(),
        home_pools: String::new(),
        home_pools_off: false,
        operator_secret_sha256: None,
        operator_worker: None,
        suppliers_file: None,
    }
}

#[test]
fn home_pool_settings() {
    // Defaults: solo pool and pool= hosts as given, lower-cased.
    let c = HomePoolArgs {
        home_solo_upstream: "stratum+tcp://solo.example:3333".into(),
        home_pools: " Pool.Example , ,other.example".into(),
        operator_secret_sha256: Some(format!(" {} ", "AB".repeat(32))),
        operator_worker: Some(" hashu ".into()),
        ..home()
    }
    .config()
    .unwrap();
    assert_eq!(c.solo_upstream.as_deref(), Some("solo.example:3333"));
    assert_eq!(c.allowed_hosts, ["pool.example", "other.example"]);
    assert_eq!(c.operator_secret_sha256, Some("ab".repeat(32)));
    assert_eq!(c.operator_worker.as_deref(), Some("hashu"));

    // `off` (or blank) turns address detection off.
    assert_eq!(home().config().unwrap().solo_upstream, None);
    let blank = HomePoolArgs {
        home_solo_upstream: " ".into(),
        operator_worker: Some("  ".into()),
        ..home()
    }
    .config()
    .unwrap();
    assert_eq!((blank.solo_upstream, blank.operator_worker), (None, None));

    // Home pools off keeps only the operator's own-rig settings.
    let off = HomePoolArgs {
        home_pools_off: true,
        home_pools: "pool.example".into(),
        operator_secret_sha256: Some("cd".repeat(32)),
        ..home()
    }
    .config()
    .unwrap();
    assert!(off.allowed_hosts.is_empty());
    assert_eq!(off.operator_secret_sha256, Some("cd".repeat(32)));

    for bad in ["abc", &"zz".repeat(32)] {
        let err = HomePoolArgs {
            operator_secret_sha256: Some(bad.to_string()),
            ..home()
        }
        .config()
        .unwrap_err();
        assert!(err.to_string().contains("64 hex characters"), "{err}");
    }
    let err = HomePoolArgs {
        home_solo_upstream: "solo.example".into(),
        ..home()
    }
    .config()
    .unwrap_err();
    assert!(err.to_string().contains("--home-solo-upstream"), "{err}");

    // No suppliers file: an empty registry with no path to watch. A
    // missing file reads as empty but is watched for when it appears.
    let none = home().registry();
    assert!(none.names().is_empty() && !none.path_configured());
    let r = HomePoolArgs {
        suppliers_file: Some("/nonexistent/suppliers.json".into()),
        ..home()
    }
    .registry();
    assert!(r.names().is_empty() && r.path_configured());
}

fn free_addr() -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}

fn run_args(upstream: &str, bind: SocketAddr) -> RunArgs {
    RunArgs {
        bind,
        upstream: upstream.into(),
        switch_mode: SwitchMode::Seamless,
        metrics_interval: 0,
        control_bind: None,
        control_allow_open: false,
        // Test pools run on loopback.
        allow_private_pools: true,
        home: HomePoolArgs {
            home_pools_off: true,
            ..home()
        },
    }
}

async fn proxy_run(args: RunArgs) -> anyhow::Result<()> {
    proxy::run(ProxyCmd {
        action: ProxyAction::Run(args),
    })
    .await
}

#[tokio::test]
async fn refuses_bad_settings() {
    let err = proxy_run(run_args("pool.example", free_addr()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("must include a port"), "{err}");

    let mut args = run_args("127.0.0.1:9", free_addr());
    args.home.operator_secret_sha256 = Some("nothex".into());
    assert!(proxy_run(args).await.is_err());

    // The control port is taken.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut args = run_args("127.0.0.1:9", free_addr());
    args.control_bind = Some(taken.local_addr().unwrap());
    let err = proxy_run(args).await.unwrap_err();
    assert!(format!("{err:#}").contains("bind control API"), "{err:#}");
}

/// A pool that answers the handshake and sends one job; reports the
/// workers that authorize.
async fn pool(seen: mpsc::UnboundedSender<String>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((sock, _)) = l.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let v: Value = serde_json::from_str(&line).unwrap();
                    let id = v["id"].clone();
                    let mut out = Vec::new();
                    match v["method"].as_str().unwrap_or_default() {
                        "mining.subscribe" => out
                            .push(json!({"id": id, "result": [[], "abcdef01", 8], "error": null})),
                        "mining.authorize" => {
                            let _ =
                                seen.send(v["params"][0].as_str().unwrap_or_default().to_string());
                            out.push(json!({"id": id, "result": true, "error": null}));
                            out.push(json!({"id": null, "method": "mining.set_difficulty", "params": [1.0]}));
                            out.push(json!({"id": null, "method": "mining.notify", "params": ["j", H, "aa", "bb", [], "20000000", "1d00ffff", "60000000", true]}));
                        }
                        _ => out.push(json!({"id": id, "result": true, "error": null})),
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

#[tokio::test]
async fn forwards_a_miner_and_reports_it_on_the_control_api() {
    let (tx, mut seen) = mpsc::unbounded_channel();
    let upstream = pool(tx).await;
    let (bind, control) = (free_addr(), free_addr());
    let mut args = run_args(&format!("stratum+tcp://{upstream}"), bind);
    args.control_bind = Some(control);
    args.control_allow_open = true;
    args.metrics_interval = 1;
    args.switch_mode = SwitchMode::Reconnect;
    tokio::spawn(proxy_run(args));

    // The listener binds in the background.
    let sock = loop {
        match TcpStream::connect(bind).await {
            Ok(s) => break s,
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    let (r, mut w) = sock.into_split();
    let mut lines = BufReader::new(r).lines();
    for l in [
        json!({"id": 1, "method": "mining.subscribe", "params": ["test"]}),
        json!({"id": 2, "method": "mining.authorize", "params": ["miner.1", "x"]}),
    ] {
        w.write_all(format!("{l}\n").as_bytes()).await.unwrap();
    }
    assert_eq!(timeout(T, seen.recv()).await.unwrap().unwrap(), "miner.1");
    loop {
        let l = timeout(T, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if l.contains("mining.notify") {
            break;
        }
    }

    let status: Value = reqwest::get(format!("http://{control}/status"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["default_upstream"], upstream.as_str(), "{status}");
    assert!(
        status["metrics"]["connections_accepted"].as_u64().unwrap() >= 1,
        "{status}"
    );
    // Long enough for a metrics log line.
    tokio::time::sleep(Duration::from_millis(1100)).await;
}
