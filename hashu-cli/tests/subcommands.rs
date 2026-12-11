//! The operator's small subcommands, run in process: `hashu init`,
//! `hashu config show|set` and `hashu oracle ping` (against a loopback
//! stand-in for each price source).

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use hashu_cli::config::{self, ConfigAction, ConfigCmd, SetArgs, ShowArgs};
use hashu_cli::init::{self, load_keys, nsec_path, resolve_data_dir, state_path, InitCmd};
use hashu_cli::oracle::{self, OracleAction, OracleCmd, PingArgs, Source};
use hashu_mint::manifest::ManifestState;
use hashu_mint::oracle::{esplora, luxor};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn init_in(dir: &Path) -> anyhow::Result<()> {
    init::run(InitCmd {
        data_dir: Some(dir.to_path_buf()),
        no_interactive: true,
    })
    .await
}

fn load(dir: &Path) -> ManifestState {
    ManifestState::load_from_path(&state_path(dir)).unwrap()
}

fn set_args(dir: &Path) -> SetArgs {
    SetArgs {
        data_dir: Some(dir.to_path_buf()),
        instance_url: None,
        oracle_source: None,
        oracle_url: None,
        relays: None,
        name: None,
        about: None,
        nip05: None,
        lud16: None,
        website: None,
    }
}

async fn set(args: SetArgs) -> anyhow::Result<()> {
    config::run(ConfigCmd {
        action: ConfigAction::Set(Box::new(args)),
    })
    .await
}

#[tokio::test]
async fn init_writes_keys_and_state_once() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("data");
    init_in(&dir).await.unwrap();

    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&nsec_path(&dir)), 0o600);
    load_keys(&dir).unwrap();
    let s = load(&dir);
    assert_eq!(s.hashprice_oracle, "esplora");
    assert_eq!(
        s.hashprice_oracle_url.as_deref(),
        Some(esplora::DEFAULT_BASE_URL)
    );
    assert_eq!(s.relays.len(), 3);

    // A second init refuses to clobber the keys.
    let err = init_in(&dir).await.unwrap_err();
    assert!(err.to_string().contains("already initialized"), "{err}");

    // A garbled key file is an error, not a fresh key.
    std::fs::write(nsec_path(&dir), "nsec1garbage\n").unwrap();
    assert!(load_keys(&dir).is_err());
    assert!(load_keys(tmp.path()).is_err(), "no key file");
}

#[test]
fn data_dir_comes_from_the_flag_first() {
    let p = std::path::PathBuf::from("/x/y");
    assert_eq!(resolve_data_dir(Some(p.clone())).unwrap(), p);
    // Without the flag: $HASHU_DATA_DIR, else ~/.hashu. Either way an
    // absolute path (this process doesn't change its environment).
    assert!(resolve_data_dir(None).unwrap().is_absolute());
}

#[tokio::test]
async fn config_set_updates_only_the_named_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    init_in(dir).await.unwrap();

    set(SetArgs {
        instance_url: Some("https://mine.example".into()),
        relays: Some(" wss://a.example , ,wss://b.example".into()),
        name: Some("Hashu".into()),
        about: Some("Hashes for sale".into()),
        nip05: Some("_@mine.example".into()),
        lud16: Some("tips@mine.example".into()),
        website: Some("https://mine.example".into()),
        ..set_args(dir)
    })
    .await
    .unwrap();
    let s = load(dir);
    assert_eq!(s.instance_url, "https://mine.example");
    assert_eq!(s.relays, ["wss://a.example", "wss://b.example"]);
    assert_eq!(s.profile.name.as_deref(), Some("Hashu"));
    assert_eq!(s.profile.lud16.as_deref(), Some("tips@mine.example"));

    // Switching source without a URL resets it to the source's default;
    // an empty profile flag clears the field.
    set(SetArgs {
        oracle_source: Some("luxor".into()),
        about: Some(String::new()),
        ..set_args(dir)
    })
    .await
    .unwrap();
    let s = load(dir);
    assert_eq!(s.hashprice_oracle, "luxor");
    assert_eq!(
        s.hashprice_oracle_url.as_deref(),
        Some(luxor::DEFAULT_BASE_URL)
    );
    assert_eq!(s.profile.about, None);
    assert_eq!(s.profile.name.as_deref(), Some("Hashu"), "left alone");

    // An explicit URL wins; an empty one clears it. An unknown source
    // keeps whatever URL was set.
    set(SetArgs {
        oracle_source: Some("mrr".into()),
        oracle_url: Some("http://127.0.0.1:9/mrr".into()),
        ..set_args(dir)
    })
    .await
    .unwrap();
    assert_eq!(
        load(dir).hashprice_oracle_url.as_deref(),
        Some("http://127.0.0.1:9/mrr")
    );
    set(SetArgs {
        oracle_source: Some("homemade".into()),
        ..set_args(dir)
    })
    .await
    .unwrap();
    assert_eq!(
        load(dir).hashprice_oracle_url.as_deref(),
        Some("http://127.0.0.1:9/mrr")
    );
    set(SetArgs {
        oracle_url: Some(String::new()),
        ..set_args(dir)
    })
    .await
    .unwrap();
    assert_eq!(load(dir).hashprice_oracle_url, None);

    // Nothing named: nothing written.
    let before = std::fs::read(state_path(dir)).unwrap();
    set(set_args(dir)).await.unwrap();
    assert_eq!(std::fs::read(state_path(dir)).unwrap(), before);

    config::run(ConfigCmd {
        action: ConfigAction::Show(ShowArgs {
            data_dir: Some(dir.to_path_buf()),
        }),
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn config_needs_an_initialized_data_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let show = config::run(ConfigCmd {
        action: ConfigAction::Show(ShowArgs {
            data_dir: Some(tmp.path().to_path_buf()),
        }),
    })
    .await;
    assert!(show.is_err());
    assert!(set(set_args(tmp.path())).await.is_err());
}

/// Serve `routes` (path without query -> JSON or text body) on loopback,
/// one request per connection; anything else is a 404.
async fn serve(routes: HashMap<String, String>) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else {
                return;
            };
            let routes = routes.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf);
                let target = head.split(' ').nth(1).unwrap_or("/");
                let path = target.split('?').next().unwrap_or("/");
                let (status, body) = match routes.get(path) {
                    Some(b) => ("200 OK", b.clone()),
                    None => ("404 Not Found", "not found".to_string()),
                };
                let ctype = if body.starts_with(['{', '[']) {
                    "application/json"
                } else {
                    "text/plain"
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    base
}

fn ping_args(source: Source, base_url: Option<String>) -> PingArgs {
    PingArgs {
        source,
        base_url,
        // No public Esplora for regtest, so nothing leaves loopback.
        network: "regtest".into(),
        algo: "sha256ab".into(),
        window: 5,
    }
}

async fn ping(args: PingArgs) -> anyhow::Result<()> {
    oracle::run(OracleCmd {
        action: OracleAction::Ping(args),
    })
    .await
}

fn hash(n: u8) -> String {
    format!("{n:064x}")
}

fn block(n: u8, difficulty: f64, prev: Option<u8>) -> String {
    json!({
        "id": hash(n), "height": n as u32, "timestamp": 1_700_000_000u32 + n as u32 * 600,
        "difficulty": difficulty, "previousblockhash": prev.map(hash),
    })
    .to_string()
}

#[tokio::test]
async fn oracle_ping_esplora_walks_back_from_the_tip() {
    let coinbase = json!([{ "vout": [{ "value": 312_500_000u64 }, { "value": 50_000 }] }]);
    let mut routes = HashMap::from([
        ("/blocks/tip/hash".to_string(), format!("{}\n", hash(3))),
        (format!("/block/{}", hash(3)), block(3, 2e6, Some(2))),
        (format!("/block/{}", hash(2)), block(2, 2e6, Some(1))),
        (format!("/block/{}", hash(1)), block(1, 1e6, None)),
    ]);
    for n in 1..=3 {
        routes.insert(format!("/block/{}/txs/0", hash(n)), coinbase.to_string());
    }
    let base = serve(routes).await;
    // A window longer than the chain stops at genesis.
    ping(ping_args(Source::Esplora, Some(base.clone())))
        .await
        .unwrap();

    // A chain that breaks off is an error naming the block.
    let broken = serve(HashMap::from([("/blocks/tip/hash".to_string(), hash(9))])).await;
    let err = ping(ping_args(Source::Esplora, Some(broken)))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("fetch block 0"), "{err:#}");

    // Regtest has no public Esplora: --base-url is required.
    let err = ping(ping_args(Source::Esplora, None)).await.unwrap_err();
    assert!(format!("{err:#}").contains("pass --base-url"), "{err:#}");
}

#[tokio::test]
async fn oracle_ping_mrr_prints_the_floor() {
    let rig = |id: u64, price: f64| -> Value {
        json!({
            "id": id, "online": true, "status": { "status": "available" }, "minhours": "3",
            "price": { "BTC": { "enabled": true, "price": price.to_string() } },
            "hashrate": { "advertised": { "hash": "1", "type": "ph" } },
        })
    };
    let page = json!({ "success": true, "data": {
        "records": [rig(1, 0.00004), rig(2, 0.00003)], "total": "2" } });
    let base = serve(HashMap::from([("/rig".to_string(), page.to_string())])).await;
    ping(ping_args(Source::Mrr, Some(base))).await.unwrap();

    let empty = serve(HashMap::new()).await;
    assert!(ping(ping_args(Source::Mrr, Some(empty))).await.is_err());
}

#[tokio::test]
async fn oracle_ping_luxor_needs_its_key() {
    let current = json!({ "data": {
        "priceBTC": 0.00004, "priceUSD": 4.0, "timestamp": "2026-11-29T12:00:00Z" } });
    let base = serve(HashMap::from([(
        "/hashrateindex/hashprice/current".to_string(),
        current.to_string(),
    )]))
    .await;
    // This test binary's only use of the variable: unset first, then set.
    std::env::remove_var(luxor::ENV_LUXOR_API_KEY);
    let err = ping(ping_args(Source::Luxor, Some(base.clone())))
        .await
        .unwrap_err();
    assert!(err.to_string().contains(luxor::ENV_LUXOR_API_KEY), "{err}");
    std::env::set_var(luxor::ENV_LUXOR_API_KEY, "test-key");
    ping(ping_args(Source::Luxor, Some(base))).await.unwrap();
}

fn manifest_args(dir: &Path, keyset: &str) -> hashu_cli::manifest::ActionArgs {
    hashu_cli::manifest::ActionArgs {
        keyset_id: keyset.into(),
        data_dir: Some(dir.to_path_buf()),
    }
}

async fn manifest(action: hashu_cli::manifest::ManifestAction) -> anyhow::Result<()> {
    hashu_cli::manifest::run(hashu_cli::manifest::ManifestCmd { action }).await
}

#[tokio::test]
async fn manifest_dry_run_writes_nothing_and_publish_records_the_keyset() {
    use hashu_cli::manifest::ManifestAction::{DryRun, Publish};
    let dir = tempfile::tempdir().unwrap();
    // Not initialized: no state to load.
    assert!(manifest(DryRun(manifest_args(dir.path(), "00aa")))
        .await
        .is_err());
    init_in(dir.path()).await.unwrap();
    let before = std::fs::read(state_path(dir.path())).unwrap();
    manifest(DryRun(manifest_args(dir.path(), "00aa")))
        .await
        .unwrap();
    assert_eq!(std::fs::read(state_path(dir.path())).unwrap(), before);

    // Publishing to a relay nobody runs: the relay fails, the state still
    // records the keyset and the publish time.
    let mut args = set_args(dir.path());
    args.relays = Some("ws://127.0.0.1:1".into());
    set(args).await.unwrap();
    let published = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        manifest(Publish(manifest_args(dir.path(), "00aa"))),
    )
    .await
    .expect("publish gives up on a dead relay");
    published.unwrap();
    assert!(load(dir.path()).last_published_at.is_some());
    // The same keyset again is a no-op transition; a new one rotates.
    manifest(DryRun(manifest_args(dir.path(), "00aa")))
        .await
        .unwrap();
    manifest(DryRun(manifest_args(dir.path(), "00bb")))
        .await
        .unwrap();
}
