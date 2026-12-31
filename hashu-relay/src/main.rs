//! `hashu-relay`: holds miners' Stratum connections in front of the Hashu
//! daemon, so they stay connected while it restarts. See the crate docs.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use hashu_relay::tls;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Stratum relay that keeps miners connected while the Hashu daemon restarts"
)]
struct Args {
    /// Where miners connect.
    #[arg(long, env = "HASHU_RELAY_LISTEN", default_value = "0.0.0.0:3333")]
    listen: SocketAddr,
    /// The Hashu daemon's Stratum port (host:port), resolved on every dial.
    #[arg(long, env = "HASHU_RELAY_UPSTREAM", default_value = "hashu:3333")]
    upstream: String,
    /// Seconds to hold a miner while the daemon is unreachable before
    /// closing its connection.
    #[arg(long, env = "HASHU_RELAY_HOLD_SECS", default_value_t = 300)]
    hold_secs: u64,
    /// Serve TLS (`stratum+ssl`) on the same port with the certificate
    /// Caddy keeps for `--tls-domain` in this data directory (Caddy's
    /// `/data`, mounted read-only). Reloaded when Caddy renews it.
    #[arg(
        long,
        env = "HASHU_RELAY_TLS_CADDY_DATA",
        requires = "tls_domain",
        conflicts_with = "tls_cert"
    )]
    tls_caddy_data: Option<PathBuf>,
    /// The domain whose Caddy certificate to serve (the mine's domain).
    #[arg(long, env = "HASHU_RELAY_TLS_DOMAIN", requires = "tls_caddy_data")]
    tls_domain: Option<String>,
    /// Serve TLS with this PEM certificate chain (with `--tls-key`).
    #[arg(long, env = "HASHU_RELAY_TLS_CERT", requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// The PEM private key for `--tls-cert`.
    #[arg(long, env = "HASHU_RELAY_TLS_KEY", requires = "tls_cert")]
    tls_key: Option<PathBuf>,
}

/// How often the certificate files are checked for a renewal.
const TLS_RELOAD_EVERY: Duration = Duration::from_secs(300);

impl Args {
    fn tls_source(&self) -> Option<tls::Source> {
        if let (Some(data), Some(domain)) = (&self.tls_caddy_data, &self.tls_domain) {
            return Some(tls::Source::Caddy {
                data: data.clone(),
                domain: domain.clone(),
            });
        }
        if let (Some(cert), Some(key)) = (&self.tls_cert, &self.tls_key) {
            return Some(tls::Source::Files {
                cert: cert.clone(),
                key: key.clone(),
            });
        }
        None
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();
    let mut cfg = hashu_relay::Config::new(args.upstream.clone());
    cfg.hold = Duration::from_secs(args.hold_secs);
    if let Some(source) = args.tls_source() {
        let certs = Arc::new(tls::Certs::new(source));
        tokio::spawn(tls::watch(certs.clone(), TLS_RELOAD_EVERY));
        cfg.tls = Some(tls::Tls::new(certs));
    }
    // Catch SIGTERM before listening: a stop sent the moment the port
    // opens must still shut down cleanly.
    let shutdown = shutdown_signal();
    tokio::select! {
        r = hashu_relay::run(args.listen, cfg) => r,
        _ = shutdown => {
            tracing::info!("shutting down");
            Ok(())
        }
    }
}

/// Ctrl-C, or SIGTERM (`docker stop`; as PID 1 an unhandled SIGTERM is
/// ignored and Docker kills the relay after its grace period). The
/// SIGTERM handler is installed when this is called, not when awaited.
fn shutdown_signal() -> impl std::future::Future<Output = ()> {
    #[cfg(unix)]
    let term = {
        use tokio::signal::unix::{signal, SignalKind};
        signal(SignalKind::terminate()).ok()
    };
    async move {
        #[cfg(unix)]
        if let Some(mut term) = term {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
        let _ = tokio::signal::ctrl_c().await;
    }
}
