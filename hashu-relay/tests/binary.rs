//! The `hashu-relay` binary: it listens where told, stops cleanly on
//! SIGTERM (`docker stop`), and fails when its port is taken.
#![cfg(unix)]

use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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
    .env("RUST_LOG", "warn")
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    c
}

#[test]
fn listens_and_stops_on_sigterm() {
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
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    let status = relay(&addr).status().unwrap();
    assert!(!status.success());
}
