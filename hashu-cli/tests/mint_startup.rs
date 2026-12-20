//! `hashu mint run` as an operator starts it: the real binary, with a clean
//! environment, so the checks on its settings run in the order they do on a
//! server.
//!
//! - A missing or wrong required setting stops the mint at once with an
//!   error that names the setting, and nothing listens.
//! - With good settings (fixed price, fake Lightning, loopback ports) it
//!   serves the mint API and the control API, and stops cleanly on SIGTERM.

use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_hashu");

/// A loopback address nothing listens on yet, and not handed to another
/// test in this run: tests run in parallel, and the kernel may give a port
/// freed here to the next `bind(0)` before the mint binds it.
fn free_addr() -> String {
    static ISSUED: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
    loop {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let mut issued = ISSUED.lock().unwrap_or_else(|e| e.into_inner());
        if !issued.contains(&addr.port()) {
            issued.push(addr.port());
            return addr.to_string();
        }
    }
}

/// `hashu mint run` with only `PATH` from this environment (no HASHU_* or
/// PHOENIXD_* leaking in from the shell that runs the tests), a fresh data
/// dir and loopback ports, plus `extra` arguments.
fn mint_run(data_dir: &Path, extra: &[&str]) -> Command {
    let mut c = Command::new(BIN);
    c.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", data_dir)
        // Info, so startup logging runs too (it stays well under a pipe buffer).
        .env("RUST_LOG", "info")
        // Coverage runs set these; keep them so the child writes its profile.
        .envs(
            std::env::vars()
                .filter(|(k, _)| k.starts_with("LLVM_PROFILE") || k.starts_with("CARGO_LLVM_COV")),
        )
        .args(["mint", "run", "--data-dir"])
        .arg(data_dir)
        .args(["--nostr-relays", ""]);
    // Defaults for the ports `extra` does not set.
    let sets = |flag: &str| extra.iter().any(|a| a.split('=').next() == Some(flag));
    if !sets("--stratum-bind") {
        c.args(["--stratum-bind", &free_addr()]);
    }
    if !sets("--listen") {
        c.args(["--listen", &free_addr()]);
    }
    if !sets("--control-bind") {
        c.args(["--control-bind", ""]);
    }
    c.args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

/// Run until it exits (it must, within 60 s) and return its output.
fn exits(mut c: Command) -> Output {
    let mut child = c.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("hashu mint run did not stop on a bad setting");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Starting with `extra` fails, and the error names `needle`.
fn refuses(extra: &[&str], needle: &str) {
    let dir = tempfile::tempdir().unwrap();
    let mut out = exits(mint_run(dir.path(), extra));
    // Something outside this run took a port between picking and binding:
    // try again on fresh ports, unless the test is about that port.
    for _ in 0..3 {
        let err = String::from_utf8_lossy(&out.stderr);
        if needle.contains("in use") || !err.contains("Address already in use") {
            break;
        }
        out = exits(mint_run(dir.path(), extra));
    }
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "{extra:?} should not start; stderr:\n{err}"
    );
    assert!(
        err.contains(needle),
        "{extra:?}: expected {needle:?} in stderr:\n{err}"
    );
}

const GOOD: &[&str] = &[
    "--upstream",
    "stratum+tcp://127.0.0.1:9",
    "--price",
    "fixed",
    "--msat-per-pih",
    "600",
    "--lightning",
    "fake",
];

/// GOOD with `flag` set to `value` instead (`--flag=value`, so a value
/// starting with `-` stays a value).
fn good_with(flag: &str, value: &str) -> Vec<String> {
    let mut v: Vec<String> = GOOD.iter().map(|s| s.to_string()).collect();
    if let Some(i) = v.iter().position(|a| a == flag) {
        v.drain(i..i + 2);
    }
    v.push(format!("{flag}={value}"));
    v
}

fn refuses_with(flag: &str, value: &str, needle: &str) {
    let args = good_with(flag, value);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    refuses(&args, needle);
}

#[test]
fn no_upstream_pool_is_refused() {
    refuses(
        &["--price", "fixed", "--msat-per-pih", "600"],
        "HASHU_UPSTREAM is not set",
    );
    refuses_with("--upstream", "  ", "HASHU_UPSTREAM is not set");
}

#[test]
fn an_upstream_that_is_not_stratum_is_refused() {
    refuses_with(
        "--upstream",
        "http://pool.example:3333",
        "HASHU_UPSTREAM must be stratum+tcp://",
    );
}

#[test]
fn a_default_pool_account_with_a_dot_is_refused() {
    refuses_with(
        "--upstream-account",
        "hashu.rig",
        "HASHU_UPSTREAM_ACCOUNT: account must not contain",
    );
}

#[test]
fn a_fixed_price_needs_a_price() {
    refuses(
        &[
            "--upstream",
            "stratum+tcp://127.0.0.1:9",
            "--price",
            "fixed",
            "--lightning",
            "fake",
        ],
        "--price fixed needs --msat-per-pih",
    );
    refuses_with(
        "--msat-per-pih",
        "0",
        "--msat-per-pih must be a positive number",
    );
    refuses_with(
        "--msat-per-pih",
        "-0.5",
        "--msat-per-pih must be a positive number",
    );
}

#[test]
fn out_of_range_settings_are_refused() {
    refuses_with("--heat-j-per-th", "0", "--heat-j-per-th");
    refuses_with(
        "--contact",
        "no-colon",
        "HASHU_MINT_CONTACT entries must be method:info",
    );
    refuses_with(
        "--app-url",
        "app.example.com",
        "--app-url must be an http(s) URL",
    );
    refuses_with(
        "--terms-url",
        "https://example.com/terms",
        "terms need --seller-name",
    );
}

#[test]
fn an_open_control_port_needs_a_login() {
    refuses_with(
        "--control-bind",
        "0.0.0.0:0",
        "is reachable from other machines but has no operator login",
    );
    let mut args: Vec<&str> = GOOD.to_vec();
    let control = free_addr();
    args.extend([
        "--control-bind",
        &control,
        "--operator-password-hash",
        "not-a-bcrypt-hash",
    ]);
    refuses(&args, "--operator-password-hash");
}

fn get(url: &str) -> Option<String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let r = reqwest::get(url).await.ok()?;
        r.status().is_success().then_some(())?;
        r.text().await.ok()
    })
}

fn terminate(child: &mut Child) -> Output {
    // SIGTERM, not kill: the daemon shuts down cleanly (and a coverage
    // build writes its profile on the way out).
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = std::mem::replace(child, Command::new("true").spawn().unwrap());
    out.wait_with_output().unwrap()
}

#[test]
fn good_settings_serve_the_mint_and_control_api() {
    let dir = tempfile::tempdir().unwrap();
    let listen = free_addr();
    let control = free_addr();
    let mut args: Vec<&str> = GOOD.to_vec();
    args.extend(["--listen", &listen, "--control-bind", &control]);
    args.extend(["--upstream-account", "hashu"]);
    let mut child = mint_run(dir.path(), &args).spawn().unwrap();

    let info_url = format!("http://{listen}/v1/info");
    let deadline = Instant::now() + Duration::from_secs(60);
    let info = loop {
        if let Some(body) = get(&info_url) {
            break body;
        }
        if let Some(status) = child.try_wait().unwrap() {
            let out = child.wait_with_output().unwrap();
            panic!(
                "mint exited ({status}) before serving:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(Instant::now() < deadline, "mint API never came up");
        std::thread::sleep(Duration::from_millis(100));
    };
    let info: serde_json::Value = serde_json::from_str(&info).unwrap();
    assert!(info["pubkey"].is_string(), "{info}");
    // Which build answered (NUT-06 `version`), e.g. hashu/2026.1216.1+abc1234.
    let version = info["version"].as_str().expect("NUT-06 version");
    assert!(
        version.starts_with(&format!("hashu/{}", env!("CARGO_PKG_VERSION"))),
        "{version}"
    );

    let status = get(&format!("http://{control}/status")).expect("control API");
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["active_redemptions"], 0, "{status}");
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"), "{status}");
    assert_eq!(status["default_upstream"], "127.0.0.1:9");
    let op = get(&format!("http://{control}/api/operator")).expect("operator API");
    let op: serde_json::Value = serde_json::from_str(&op).unwrap();
    assert_eq!(op["mint"]["controls"]["price_source"], "fixed", "{op}");
    assert_eq!(op["mint"]["price"]["msat_per_pih"], 600, "{op}");
    assert_eq!(op["build"]["version"], env!("CARGO_PKG_VERSION"), "{op}");
    let pool = get(&format!("http://{control}/api/default-pool")).expect("default pool");
    let pool: serde_json::Value = serde_json::from_str(&pool).unwrap();
    assert_eq!(pool["account"], "hashu", "{pool}");
    assert_eq!(pool["source"], "env", "{pool}");
    assert_eq!(pool["url"], "stratum+tcp://127.0.0.1:9", "{pool}");

    let out = terminate(&mut child);
    assert!(
        out.status.success(),
        "mint did not stop cleanly ({}):\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    // It made its data dir: database and redemption ledger.
    assert!(dir.path().join("mint.sqlite").exists());
    assert!(dir.path().join("redemptions.jsonl").exists());
}

const ZPUB: &str = "zpub6rFR7y4Q2AijBEqTUquhVz398htDFrtymD9xYYfG1m4wAcvPhXNfE3EfH1r1ADqtfSdVCToUG868RvUUkgDKf31mGDtKsAYz2oz2AGutZYs";
const DEPOSIT: &str = "0x1111111111111111111111111111111111111111";

fn good_plus(extra: &[&str]) -> Vec<String> {
    GOOD.iter().chain(extra).map(|s| s.to_string()).collect()
}

fn refuses_plus(extra: &[&str], needle: &str) {
    let args = good_plus(extra);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    refuses(&args, needle);
}

#[test]
fn a_half_set_designated_pool_is_refused() {
    refuses_plus(
        &["--epochs", "--expired-pool-mint", "https://mint.example"],
        "without HASHU_EXPIRED_POOL_STRATUM",
    );
    refuses_plus(
        &[
            "--expired-pool-mint",
            "https://mint.example",
            "--expired-pool-stratum",
            "stratum+tcp://pool.example:3333",
        ],
        "needs epochs on",
    );
}

#[test]
fn bad_rail_settings_are_refused() {
    // A stablecoin rail with nothing to price it in dollars.
    refuses_plus(
        &[
            "--usdt-deposit",
            DEPOSIT,
            "--usdt-rpc",
            "http://127.0.0.1:9",
        ],
        "need a price",
    );
    refuses_plus(
        &["--usdt-deposit", DEPOSIT, "--usdt-per-pih=0"],
        "--usdt-per-pih must be at least",
    );
    refuses_plus(
        &["--usdc-deposit", "not-an-address", "--usdt-per-pih", "1"],
        "USDC rail",
    );
    refuses_plus(&["--onchain-xpub", "xpub-nope"], "on-chain xpub");
    // A market price on a network without a public Esplora.
    let mut args: Vec<&str> = GOOD.to_vec();
    args[3] = "esplora";
    args.truncate(4);
    args.extend(["--lightning", "fake", "--network", "regtest"]);
    refuses(&args, "no public Esplora for regtest");
}

/// On-chain settings that can't work are refused before anything starts.
#[test]
fn bad_onchain_settings_are_refused() {
    for (flag, value, needle) in [
        (
            "--onchain-confirmations",
            "0",
            "HASHU_ONCHAIN_CONFIRMATIONS",
        ),
        ("--onchain-max-open", "0", "HASHU_ONCHAIN_MAX_OPEN"),
        ("--onchain-backend", "electrum", "HASHU_ONCHAIN_BACKEND"),
        (
            "--onchain-address-type",
            "p2wsh",
            "HASHU_ONCHAIN_ADDRESS_TYPE",
        ),
        ("--onchain-network", "moon", "HASHU_ONCHAIN_NETWORK"),
        ("--onchain-proxy", "not-an-addr", "HASHU_ONCHAIN_PROXY"),
        (
            "--onchain-checkpoint",
            "garbage",
            "HASHU_ONCHAIN_CHECKPOINT",
        ),
    ] {
        let flag_value = format!("{flag}={value}");
        refuses_plus(&["--onchain-xpub", ZPUB, &flag_value], needle);
    }
}

/// The on-chain rail's default light client asks Esplora for a starting
/// block unless one is given; with Esplora unreachable the mint refuses.
#[test]
fn the_light_client_needs_a_starting_block() {
    refuses_plus(
        &[
            "--onchain-xpub",
            ZPUB,
            "--onchain-esplora",
            "http://127.0.0.1:9",
        ],
        "light client starting block",
    );
}

/// Every optional rail on at once, each pointed at a loopback address
/// nothing answers on: the mint still starts, lists each rail, and stops
/// cleanly. With `HASHU_TEST_OPS_DB` set (CI) it also saves the dashboard
/// feed there.
#[test]
fn all_rails_start_without_their_backends() {
    let dir = tempfile::tempdir().unwrap();
    let listen = free_addr();
    let control = free_addr();
    let suppliers = dir.path().join("suppliers.json");
    std::fs::write(&suppliers, "{}").unwrap();
    let suppliers = suppliers.to_str().unwrap().to_string();
    // A saved designated pool that no longer checks out is left off.
    std::fs::write(
        dir.path().join("operator-settings.json"),
        r#"{"expired_pool":{"on":true,"mint":"ftp://x","stratum":"stratum+tcp://pool.example:3333"}}"#,
    )
    .unwrap();
    let ops_db = std::env::var("HASHU_TEST_OPS_DB").unwrap_or_default();
    let esplora = fake_esplora("900000");
    let mut args = good_plus(&[
        "--epochs",
        "--epoch-esplora",
        &esplora,
        "--usdt-deposit",
        DEPOSIT,
        "--usdt-rpc",
        "http://127.0.0.1:9",
        "--usdc-deposit",
        DEPOSIT,
        "--usdc-rpc",
        "http://127.0.0.1:9",
        "--usdt-per-pih",
        "0.5",
        "--onchain-xpub",
        ZPUB,
        "--onchain-esplora",
        "http://127.0.0.1:9",
        // The light client (the default) needs a starting block first;
        // see `the_light_client_needs_a_starting_block`.
        "--onchain-backend",
        "esplora",
        "--onchain-min-sats",
        "1000",
        "--suppliers-file",
        &suppliers,
        "--listen",
        &listen,
        "--control-bind",
        &control,
    ]);
    if !ops_db.is_empty() {
        args.extend(["--ops-database-url".to_string(), ops_db]);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut child = mint_run(dir.path(), &args).spawn().unwrap();

    let deadline = Instant::now() + Duration::from_secs(90);
    let op = loop {
        if let Some(body) = get(&format!("http://{control}/api/operator")) {
            break body;
        }
        if let Some(status) = child.try_wait().unwrap() {
            let out = child.wait_with_output().unwrap();
            panic!(
                "mint exited ({status}) before serving:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(Instant::now() < deadline, "control API never came up");
        std::thread::sleep(Duration::from_millis(100));
    };
    let info = get(&format!("http://{listen}/v1/info")).expect("mint API");
    for method in ["usdt", "usdc", "btc", "epoch"] {
        assert!(
            info.contains(&format!("\"{method}\"")),
            "{method} missing: {info}"
        );
    }
    assert!(op.contains("\"mint\""), "{op}");
    // Claims on an expired epoch's pool pay are melts. cdk quotes a melt
    // only if NUT-05 lists it, else "Unit unsupported" (11013), which is
    // what every claim on the live mine got before this was fixed.
    let info_json: serde_json::Value = serde_json::from_str(&info).unwrap();
    let listed = |nut: &str| {
        info_json["nuts"][nut]["methods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["method"] == "expired")
    };
    assert!(listed("5"), "no expired melt: {info}");
    assert!(!listed("4"), "expired listed as a way to mint: {info}");
    let xp = get(&format!("http://{control}/api/expired-pool")).expect("expired pool");
    let xp: serde_json::Value = serde_json::from_str(&xp).unwrap();
    assert_eq!(xp["available"], true, "{xp}");
    assert_eq!(xp["source"], "settings", "{xp}");
    assert_eq!(xp["on"], false, "{xp}");

    let out = terminate(&mut child);
    assert!(
        out.status.success(),
        "mint did not stop cleanly ({}):\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    // The on-chain rail keeps its orders beside the database.
    assert!(
        std::fs::read_dir(dir.path()).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("onchain")),
        "no on-chain state file"
    );
}

/// A public mine as the live one runs: its own URL and supplier domain, a
/// supplier registered, the waitlist on, and terms served from a file with
/// every placeholder filled in.
#[test]
fn a_public_mine_serves_suppliers_terms_and_the_waitlist() {
    let dir = tempfile::tempdir().unwrap();
    let listen = free_addr();
    let control = free_addr();
    let suppliers = dir.path().join("suppliers.json");
    std::fs::write(
        &suppliers,
        serde_json::json!({ "suppliers": { "alice": {
            "secret_sha256": "ab".repeat(32), "key_sha256": "cd".repeat(32) } } })
        .to_string(),
    )
    .unwrap();
    let terms = dir.path().join("terms.md");
    std::fs::write(
        &terms,
        "# Terms\n\nSold by {{SELLER_NAME}} ({{SELLER_ENTITY}}), under {{GOVERNING_LAW}}. \
         Disputes: {{ARBITRATION_RULES}} in {{ARBITRATION_VENUE}}. Contact {{CONTACT}}.\n",
    )
    .unwrap();
    let (suppliers, terms) = (
        suppliers.to_str().unwrap().to_string(),
        terms.to_str().unwrap().to_string(),
    );
    let esplora = fake_esplora("900000");
    let args = good_plus(&[
        "--epochs",
        "--epoch-esplora",
        &esplora,
        "--mint-url",
        "https://mint.hashu.example",
        "--supplier-domain",
        "Hashu.Example.",
        "--mine-aliases",
        "Mint.Old.Example. mint.hashu.example,, older.example mint.old.example",
        "--suppliers-file",
        &suppliers,
        "--waitlist",
        "--app-url",
        "https://app.hashu.example/",
        "--terms-file",
        &terms,
        "--seller-name",
        "Example Mining",
        "--seller-entity",
        "Example Mining, LLC",
        "--terms-governing-law",
        "the laws of Texas",
        "--terms-arbitration-rules",
        "AAA rules",
        "--terms-arbitration-venue",
        "Travis County",
        "--terms-contact",
        "terms@hashu.example",
        "--listen",
        &listen,
        "--control-bind",
        &control,
    ]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut child = mint_run(dir.path(), &args).spawn().unwrap();

    let deadline = Instant::now() + Duration::from_secs(90);
    let page = loop {
        if let Some(body) = get(&format!("http://{listen}/terms/")) {
            break body;
        }
        if let Some(status) = child.try_wait().unwrap() {
            let out = child.wait_with_output().unwrap();
            panic!(
                "mint exited ({status}) before serving:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(Instant::now() < deadline, "mint API never came up");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(page.contains("Example Mining, LLC"), "{page}");
    assert!(page.contains("Travis County"), "{page}");
    let form = get(&format!("http://{listen}/waitlist/")).expect("waitlist form");
    assert!(
        form.contains("hashu.example"),
        "supplier domain on the form"
    );
    assert!(
        get(&format!("http://{control}/waitlist")).is_some(),
        "operator's waitlist"
    );
    // Alice's own mine, on her host: started on first use, with its own
    // epochs and plan.
    let at_alice = |path: &str| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let r = reqwest::Client::new()
                .get(format!("http://{listen}{path}"))
                .header("host", "alice.hashu.example")
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        })
    };
    let (status, info) = at_alice("/v1/info");
    assert_eq!(status, 200, "{info}");
    assert!(info.contains("alice"), "{info}");
    // The mine's aliases: listed after its own URL, which stays first
    // (the primary), and Alice's mine answers under them too.
    let own: serde_json::Value =
        serde_json::from_str(&get(&format!("http://{listen}/v1/info")).unwrap()).unwrap();
    assert_eq!(
        own["urls"],
        serde_json::json!([
            "https://mint.hashu.example",
            "https://mint.old.example",
            "https://older.example"
        ])
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let old_alice = rt.block_on(async {
        reqwest::Client::new()
            .get(format!("http://{listen}/v1/info"))
            .header("host", "alice.mint.old.example")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    assert!(old_alice.contains("alice"), "{old_alice}");
    let (status, plan) = at_alice("/v1/hashu/plan");
    assert_eq!(status, 200, "{plan}");
    let (status, keysets) = at_alice("/v1/keysets");
    assert_eq!(status, 200, "{keysets}");

    let out = terminate(&mut child);
    assert!(
        out.status.success(),
        "mint did not stop cleanly ({}):\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn terms_file_problems_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let terms = dir.path().join("terms.md");
    std::fs::write(&terms, "Sold by {{SELLER_NAME}}, contact {{CONTACT}}.\n").unwrap();
    let terms = terms.to_str().unwrap();
    // The terms name a contact nobody set.
    refuses_plus(
        &["--terms-file", terms, "--seller-name", "Example"],
        "--terms-contact",
    );
    // Terms from a file and a URL at once.
    refuses_plus(
        &[
            "--terms-file",
            terms,
            "--terms-url",
            "https://example.com/terms",
            "--seller-name",
            "Example",
            "--terms-contact",
            "terms@example.com",
        ],
        "not both",
    );
}

/// Starting with `extra` in a data directory `prepare` set up fails, and
/// the error names `needle`.
fn refuses_in(prepare: impl Fn(&Path), extra: &[&str], needle: &str) {
    let dir = tempfile::tempdir().unwrap();
    prepare(dir.path());
    let out = exits(mint_run(dir.path(), extra));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "should not start; stderr:\n{err}");
    assert!(
        err.contains(needle),
        "expected {needle:?} in stderr:\n{err}"
    );
}

/// Damaged files in the data directory, a taken Stratum port and a
/// Lightning node with no settings stop the mint before it serves.
#[test]
fn damaged_files_taken_ports_and_missing_node_settings_are_refused() {
    let write = |name: &'static str, body: &'static str| {
        move |d: &Path| std::fs::write(d.join(name), body).unwrap()
    };
    refuses_in(write("seed.hex", "zz"), GOOD, "decode");
    refuses_in(write("seed.hex", "abcd"), GOOD, "must hold 64");
    refuses_in(write("capacity.json", "{"), GOOD, "capacity.json");

    // Something else holds the Stratum port.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().to_string();
    refuses_in(
        |_| {},
        &good_plus(&["--stratum-bind", &port])
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        "bind Stratum",
    );

    // phoenixd asked for, with no URL or password in the environment.
    let args = good_with("--lightning", "phoenixd");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    refuses(&args, "phoenixd");
}

/// A market price whose source is down at startup, on every interface,
/// with a dollar-priced stablecoin rail and the light client: the mine
/// still serves (quotes wait for a price), logs its metrics, and stops
/// cleanly.
#[test]
fn a_market_price_that_is_down_at_startup_still_serves() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_addr().rsplit_once(':').unwrap().1.to_string();
    let listen = format!("0.0.0.0:{port}");
    let args = [
        "--upstream",
        "stratum+tcp://127.0.0.1:9",
        "--price",
        "mrr",
        "--mrr-api-base",
        "http://127.0.0.1:9",
        "--markup-bps",
        "100",
        "--lightning",
        "fake",
        "--metrics-interval",
        "1",
        "--listen",
        &listen,
        // A stablecoin rail priced from the market price and a dollar rate.
        "--usdt-deposit",
        DEPOSIT,
        "--usdt-rpc",
        "http://127.0.0.1:9",
        "--usd-per-btc",
        "100000",
        // The light client from a given block, through pinned peers and a
        // proxy that aren't there: it starts and keeps trying.
        "--onchain-xpub",
        ZPUB,
        "--onchain-checkpoint",
        "840000:0000000000000000000320283a032748cef8227873ff4872689bf23f1cda83a5",
        "--onchain-peers",
        "127.0.0.1:1",
        "--onchain-proxy",
        "127.0.0.1:2",
    ];
    let mut child = mint_run(dir.path(), &args).spawn().unwrap();
    let info_url = format!("http://127.0.0.1:{port}/v1/info");
    let deadline = Instant::now() + Duration::from_secs(60);
    while get(&info_url).is_none() {
        if let Some(status) = child.try_wait().unwrap() {
            let out = child.wait_with_output().unwrap();
            panic!(
                "mint exited ({status}) before serving:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(Instant::now() < deadline, "mint API never came up");
        std::thread::sleep(Duration::from_millis(100));
    }
    // Long enough for one metrics line.
    std::thread::sleep(Duration::from_millis(2500));
    let out = terminate(&mut child);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{}:\n{err}", out.status);
    assert!(err.contains("mrr fetch failed"), "{err}");
    assert!(err.contains("HASHU_MINT_URL is not set"), "{err}");
    assert!(err.contains("proxy metrics"), "{err}");
}

/// An Esplora that answers every request with `body` (the chain tip
/// height is all the epoch clock asks). Runs until the test ends.
fn fake_esplora(body: &'static str) -> String {
    use std::io::{Read, Write};
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

/// Epochs on, with the chain tip known: the mine dates vouchers to the
/// current epoch, lists its epochs and plan, and the dashboard's supply
/// shows the future epochs on sale.
#[test]
fn epochs_follow_the_chain_into_the_dashboard() {
    let dir = tempfile::tempdir().unwrap();
    let listen = free_addr();
    let control = free_addr();
    let esplora = fake_esplora("900000");
    let args = good_plus(&[
        "--epochs",
        "--epoch-esplora",
        &esplora,
        "--listen",
        &listen,
        "--control-bind",
        &control,
        // A designated pool for expired epochs (#228), unreachable here.
        "--expired-pool-mint",
        "http://127.0.0.1:9",
        "--expired-pool-stratum",
        "stratum+tcp://pool.example:3333",
    ]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut child = mint_run(dir.path(), &args).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    let supply = loop {
        if let Some(body) = get(&format!("http://{control}/api/supply")) {
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            if v["epochs"].as_array().is_some_and(|e| !e.is_empty()) {
                break v;
            }
        }
        if let Some(status) = child.try_wait().unwrap() {
            let out = child.wait_with_output().unwrap();
            panic!(
                "mint exited ({status}):\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(Instant::now() < deadline, "no future epochs on sale");
        std::thread::sleep(Duration::from_millis(200));
    };
    // 900000 is in epoch 446; the ones after it are on sale.
    assert!(
        supply["epochs"][0]["epoch"].as_u64().unwrap() > 446,
        "{supply}"
    );
    let epochs = get(&format!("http://{listen}/v1/hashu/epochs")).expect("epochs");
    assert!(epochs.contains("446"), "{epochs}");
    assert!(epochs.contains("\"expired_pool\""), "{epochs}");
    assert!(epochs.contains("pool.example:3333"), "{epochs}");
    let xp = get(&format!("http://{control}/api/expired-pool")).expect("expired pool");
    let xp: serde_json::Value = serde_json::from_str(&xp).unwrap();
    assert_eq!(xp["source"], "env", "{xp}");
    assert_eq!(xp["on"], true, "{xp}");
    let plan = get(&format!("http://{listen}/v1/hashu/plan")).expect("plan");
    assert!(plan.contains("upcoming"), "{plan}");
    let plan = get(&format!("http://{control}/api/plan")).expect("operator plan");
    assert!(plan.contains("upcoming"), "{plan}");

    let out = terminate(&mut child);
    assert!(
        out.status.success(),
        "{}:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}
