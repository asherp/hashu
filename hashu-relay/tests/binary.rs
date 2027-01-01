//! The `hashu-relay` binary: it listens where told, stops cleanly on
//! SIGTERM (`docker stop`), and fails when its port is taken.
#![cfg(unix)]

use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Tests here pick a free port, drop it and hand it to a relay; run in
/// parallel, another test could take that port first, and a connect would
/// reach the wrong listener. One at a time, nothing else grabs it.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn relay(listen: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hashu-relay"));
    c.args([
        "--listen",
        listen,
        "--upstream",
        "127.0.0.1:9",
        "--hold-secs",
        "1",
    ])
    .env("RUST_LOG", "info")
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    c
}

#[test]
fn listens_and_stops_on_sigterm() {
    let _serial = serial();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let mut child = relay(&addr).spawn().unwrap();
    let start = Instant::now();
    while std::net::TcpStream::connect(&addr).is_err() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "relay never listened"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = child.wait().unwrap();
    assert!(status.success(), "{status}");
}

#[test]
fn a_taken_port_is_an_error() {
    let _serial = serial();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    let status = relay(&addr).status().unwrap();
    assert!(!status.success());
}

/// With `--tls-cert`/`--tls-key` the port answers a TLS handshake with
/// that certificate (the handshake needs no daemon).
#[test]
fn serves_tls_with_cert_files() {
    let _serial = serial();
    use std::io::{Read, Write};
    use std::sync::Arc;

    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName};

    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let mut child = relay(&addr)
        .args([
            "--tls-cert",
            &format!("{fixtures}/mine-cert.pem"),
            "--tls-key",
            &format!("{fixtures}/mine-key.pem"),
        ])
        .spawn()
        .unwrap();

    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(include_bytes!("fixtures/test-ca.pem")) {
        roots.add(c.unwrap()).unwrap();
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    // The certificate loads just after the port opens: retry briefly.
    let start = Instant::now();
    let done = loop {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no TLS handshake"
        );
        let Ok(mut sock) = std::net::TcpStream::connect(&addr) else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut conn =
            rustls::ClientConnection::new(cfg.clone(), ServerName::try_from("localhost").unwrap())
                .unwrap();
        let mut tls = rustls::Stream::new(&mut conn, &mut sock);
        if tls.write_all(b"{}\n").and_then(|_| tls.flush()).is_ok() {
            // Handshake done; the relay holds the miner (no daemon), so
            // a read just times out or ends.
            let _ = tls.read(&mut [0u8; 1]);
            break true;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(done);
    stop(&mut child);
}

#[test]
fn tls_flags_need_their_pair() {
    let _serial = serial();
    for args in [
        &["--tls-cert", "/x.pem"][..],
        &["--tls-key", "/x.pem"][..],
        &["--tls-caddy-data", "/data"][..],
        &["--tls-domain", "mine.example.com"][..],
    ] {
        let status = relay("127.0.0.1:0").args(args).status().unwrap();
        assert!(!status.success(), "{args:?}");
    }
}

/// Caddy's data directory without a certificate yet: the relay still
/// serves plain Stratum (and logs that TLS waits for one).
#[test]
fn starts_before_caddy_has_a_certificate() {
    let _serial = serial();
    let data = tempfile::tempdir().unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let mut child = relay(&addr)
        .args([
            "--tls-caddy-data",
            data.path().to_str().unwrap(),
            "--tls-domain",
            "mine.example.com",
        ])
        .spawn()
        .unwrap();
    let start = Instant::now();
    while std::net::TcpStream::connect(&addr).is_err() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "relay never listened"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(child.try_wait().unwrap().is_none());
    stop(&mut child);
}

/// SIGTERM and wait, so the relay exits cleanly (and writes its coverage
/// profile under `cargo llvm-cov`, which a kill would lose).
fn stop(child: &mut std::process::Child) {
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    assert!(child.wait().unwrap().success());
}
