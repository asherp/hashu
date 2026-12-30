//! TLS on the relay's Stratum port: a miner that opens with a TLS
//! handshake gets `stratum+ssl`, a plain one plain Stratum, on the same
//! port; the certificate reloads when it is renewed.
//!
//!     TLS or plain miner ⇄ hashu-relay ⇄ line daemon

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hashu_relay::tls::{check, Certs, Source, Tls};
use hashu_relay::{serve, Config};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

const T: Duration = Duration::from_secs(10);
const CA: &[u8] = include_bytes!("fixtures/test-ca.pem");
const CERT: &[u8] = include_bytes!("fixtures/mine-cert.pem");
const KEY: &[u8] = include_bytes!("fixtures/mine-key.pem");
const RENEWED_CA: &[u8] = include_bytes!("fixtures/renewed-ca.pem");
const RENEWED_CERT: &[u8] = include_bytes!("fixtures/renewed-cert.pem");
const RENEWED_KEY: &[u8] = include_bytes!("fixtures/renewed-key.pem");

/// Answers every request: subscribe with an extranonce, the rest `true`.
async fn daemon() -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((sock, _)) = l.accept().await {
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let v: Value = serde_json::from_str(&line).unwrap();
                    let id = v["id"].clone();
                    if id.is_null() {
                        continue;
                    }
                    let result = match v["method"].as_str() {
                        Some("mining.subscribe") => {
                            json!([[["mining.notify", "s"]], "aa000001", 8])
                        }
                        _ => json!(true),
                    };
                    let out = json!({"id": id, "result": result, "error": null});
                    if w.write_all(format!("{out}\n").as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    addr
}

async fn relay(tls: Option<Tls>) -> String {
    logs();
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let mut cfg = Config::new(daemon().await);
    cfg.tls = tls;
    tokio::spawn(serve(l, cfg));
    addr
}

/// Log to the test output, so log lines (and their arguments) run.
fn logs() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
}

fn write(dir: &Path, name: &str, bytes: &[u8]) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), bytes).unwrap();
}

fn files(dir: &Path, cert: &[u8], key: &[u8]) -> Source {
    write(dir, "cert.pem", cert);
    write(dir, "key.pem", key);
    Source::Files {
        cert: dir.join("cert.pem"),
        key: dir.join("key.pem"),
    }
}

fn loaded(source: Source) -> Tls {
    let certs = Arc::new(Certs::new(source));
    assert!(certs.reload().unwrap());
    Tls::new(certs)
}

/// Trusts both test CAs.
fn connector() -> TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(CA).chain(CertificateDer::pem_slice_iter(RENEWED_CA)) {
        roots.add(c.unwrap()).unwrap();
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(cfg))
}

async fn tls_connect(addr: &str) -> std::io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let sock = TcpStream::connect(addr).await.unwrap();
    timeout(
        T,
        connector().connect(ServerName::try_from("localhost").unwrap(), sock),
    )
    .await
    .unwrap()
}

/// Subscribe and return the daemon's answer.
async fn subscribe<S: AsyncRead + AsyncWrite + Unpin>(s: S) -> Value {
    let (r, mut w) = tokio::io::split(s);
    let req = json!({"id": 1, "method": "mining.subscribe", "params": ["test/1.0"]});
    w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
    let mut lines = BufReader::new(r).lines();
    let line = timeout(T, lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(&line).unwrap()
}

fn served_cert(s: &tokio_rustls::client::TlsStream<TcpStream>) -> Vec<u8> {
    s.get_ref().1.peer_certificates().unwrap()[0].to_vec()
}

fn der(pem: &[u8]) -> Vec<u8> {
    CertificateDer::pem_slice_iter(pem)
        .next()
        .unwrap()
        .unwrap()
        .to_vec()
}

#[tokio::test]
async fn tls_and_plain_miners_share_the_port() {
    let dir = tempfile::tempdir().unwrap();
    let addr = relay(Some(loaded(files(dir.path(), CERT, KEY)))).await;

    let tls = tls_connect(&addr).await.unwrap();
    assert_eq!(served_cert(&tls), der(CERT));
    let v = subscribe(tls).await;
    assert_eq!(v["id"], 1);
    assert_eq!(v["result"][1], "aa000001");

    let plain = TcpStream::connect(&addr).await.unwrap();
    let v = subscribe(plain).await;
    assert_eq!(v["result"][1], "aa000001");
}

#[tokio::test]
async fn without_a_certificate_tls_fails_and_plain_works() {
    let dir = tempfile::tempdir().unwrap();
    let certs = Arc::new(Certs::new(Source::Files {
        cert: dir.path().join("missing.pem"),
        key: dir.path().join("missing-key.pem"),
    }));
    assert!(certs.reload().is_err());
    logs();
    check(&certs);
    assert!(!certs.loaded());
    let addr = relay(Some(Tls::new(certs))).await;

    assert!(tls_connect(&addr).await.is_err());
    let v = subscribe(TcpStream::connect(&addr).await.unwrap()).await;
    assert_eq!(v["result"][1], "aa000001");
}

#[tokio::test]
async fn tls_off_treats_a_handshake_as_plain() {
    let addr = relay(None).await;
    // The relay reads the ClientHello as a Stratum line and closes.
    assert!(tls_connect(&addr).await.is_err());
    let v = subscribe(TcpStream::connect(&addr).await.unwrap()).await;
    assert_eq!(v["result"][1], "aa000001");
}

#[tokio::test]
async fn a_renewed_certificate_is_served_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let tls = loaded(files(dir.path(), CERT, KEY));
    let certs = tls.certs().clone();
    let addr = relay(Some(tls)).await;
    let first = tls_connect(&addr).await.unwrap();
    assert_eq!(served_cert(&first), der(CERT));

    assert!(!certs.reload().unwrap(), "unchanged files are not reloaded");
    files(dir.path(), RENEWED_CERT, RENEWED_KEY);
    assert!(certs.reload().unwrap());
    check(&certs);

    let second = tls_connect(&addr).await.unwrap();
    assert_eq!(served_cert(&second), der(RENEWED_CERT));
    // The miner connected before the renewal keeps its session.
    let v = subscribe(first).await;
    assert_eq!(v["result"][1], "aa000001");
}

#[tokio::test]
async fn caddy_data_serves_the_newest_certificate_for_the_domain() {
    let data = tempfile::tempdir().unwrap();
    let root = data.path().join("caddy/certificates");
    let le = root.join("acme-v02.api.letsencrypt.org-directory/localhost");
    let zerossl = root.join("acme.zerossl.com-v2-dv90/localhost");
    write(&le, "localhost.crt", CERT);
    write(&le, "localhost.key", KEY);
    // Another domain, and an issuer directory with a cert but no key.
    write(
        &root.join("acme-v02.api.letsencrypt.org-directory/other.example"),
        "other.example.crt",
        RENEWED_CERT,
    );
    write(&root.join("half/localhost"), "localhost.crt", RENEWED_CERT);

    let certs = Arc::new(Certs::new(Source::Caddy {
        data: data.path().to_path_buf(),
        domain: "localhost".into(),
    }));
    let tls = Tls::new(certs.clone());
    assert!(certs.reload().unwrap());
    let addr = relay(Some(tls)).await;
    assert_eq!(served_cert(&tls_connect(&addr).await.unwrap()), der(CERT));

    // A newer certificate from another issuer wins.
    std::thread::sleep(Duration::from_millis(20));
    write(&zerossl, "localhost.crt", RENEWED_CERT);
    write(&zerossl, "localhost.key", RENEWED_KEY);
    assert!(certs.reload().unwrap());
    assert_eq!(
        served_cert(&tls_connect(&addr).await.unwrap()),
        der(RENEWED_CERT)
    );
}

#[test]
fn caddy_data_without_the_domain_is_an_error() {
    let data = tempfile::tempdir().unwrap();
    let certs = Certs::new(Source::Caddy {
        data: data.path().to_path_buf(),
        domain: "mine.example.com".into(),
    });
    let e = certs.reload().unwrap_err();
    assert!(format!("{e:#}").contains("caddy/certificates"), "{e:#}");
    std::fs::create_dir_all(data.path().join("caddy/certificates/le")).unwrap();
    let e = certs.reload().unwrap_err();
    assert!(
        format!("{e:#}").contains("no certificate for mine.example.com"),
        "{e:#}"
    );
}

#[test]
fn bad_files_keep_the_loaded_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let certs = Certs::new(files(dir.path(), CERT, KEY));
    assert!(certs.reload().unwrap());

    // Key from another certificate.
    files(dir.path(), CERT, RENEWED_KEY);
    let e = certs.reload().unwrap_err();
    assert!(format!("{e:#}").contains("don't match"), "{e:#}");
    logs();
    check(&certs);
    assert!(certs.loaded());

    // No certificate in the file.
    files(dir.path(), b"not pem\n", KEY);
    let e = certs.reload().unwrap_err();
    assert!(format!("{e:#}").contains("no certificate"), "{e:#}");

    // No key in the file.
    files(dir.path(), CERT, b"not pem\n");
    assert!(certs.reload().is_err());
    assert!(certs.loaded());
}

#[tokio::test]
async fn watch_loads_a_certificate_that_appears_later() {
    let dir = tempfile::tempdir().unwrap();
    let source = Source::Files {
        cert: dir.path().join("cert.pem"),
        key: dir.path().join("key.pem"),
    };
    let certs = Arc::new(Certs::new(source));
    tokio::spawn(hashu_relay::tls::watch(
        certs.clone(),
        Duration::from_millis(20),
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!certs.loaded());
    files(dir.path(), CERT, KEY);
    timeout(T, async {
        while !certs.loaded() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[test]
fn config_debug_names_the_tls_source() {
    let mut cfg = Config::new("hashu:3333");
    cfg.tls = Some(Tls::new(Arc::new(Certs::new(Source::Caddy {
        data: "/caddy-data".into(),
        domain: "mine.example.com".into(),
    }))));
    let s = format!("{cfg:?}");
    assert!(s.contains("mine.example.com"), "{s}");
}
