//! `hashu proxy` subcommands — run the Stratum V1 listener.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use hashu_core::redemption::RedemptionLedger;
use hashu_proxy::control::{serve as serve_control, ControlState};
use hashu_proxy::credit::{CreditContext, ShareCrediter};
use hashu_proxy::router::{Router, SwitchMode};
use hashu_proxy::stratum::run_routed_listener;
use hashu_proxy::upstream::normalize_upstream;
use hashu_proxy::ProxyMetrics;

#[derive(Debug, Args)]
pub struct ProxyCmd {
    #[command(subcommand)]
    pub action: ProxyAction,
}

#[derive(Debug, Subcommand)]
pub enum ProxyAction {
    /// Run the Stratum V1 listener. Miners go to the upstream pool, or to a
    /// redeemer's pool while a `hashrate` redemption is active.
    Run(RunArgs),
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Address to bind for inbound miners.
    #[arg(long, default_value = "0.0.0.0:3333")]
    pub bind: SocketAddr,
    /// Upstream pool. Accepts `host:port` or a `stratum+tcp://host:port` URL.
    #[arg(long)]
    pub upstream: String,
    /// How a redemption moves miners between pools: `seamless` swaps the
    /// upstream behind the open miner connection (no reconnect; falls back
    /// to a reconnect when the miner can't be switched in place),
    /// `reconnect` closes the miner's connection so it reconnects.
    #[arg(long, env = "HASHU_SWITCH_MODE", default_value = "seamless")]
    pub switch_mode: SwitchMode,
    /// Let redeemers' pools be on private addresses (loopback, LAN,
    /// container networks). Only for local testing: buyers name the pool,
    /// so with this on they can point the proxy into this host's network.
    #[arg(long, env = "HASHU_ALLOW_PRIVATE_POOLS")]
    pub allow_private_pools: bool,
    /// Periodic metrics log interval (seconds). 0 disables.
    #[arg(long, default_value_t = 30)]
    pub metrics_interval: u64,
    /// Serve the HTTP control API (`GET /status`) here, e.g.
    /// `127.0.0.1:3334`. The Hashu MDK app polls it to know when to move
    /// miners onto the proxy. Off unless set.
    #[arg(long)]
    pub control_bind: Option<SocketAddr>,
    /// Also serve `POST /redemptions` on the control API, so a demo can
    /// open a redemption without a mint in this process. Anyone who can
    /// reach the control port can then redirect the hashrate; keep it on
    /// loopback.
    #[arg(long, requires = "control_bind")]
    pub control_allow_open: bool,
    #[command(flatten)]
    pub home: HomePoolArgs,
}

/// Home pools for small miners on the one public endpoint (see
/// `hashu_proxy::home`): a miner whose user is a Bitcoin address idles
/// on the solo pool with its own address; `pool=host:port` in the
/// password picks another allowed pool.
#[derive(Debug, Clone, Args)]
pub struct HomePoolArgs {
    /// Solo pool for miners whose user is a mainnet Bitcoin address
    /// (`host:port` or a `stratum+tcp://` / `stratum+ssl://` URL).
    /// `off` turns address detection off.
    #[arg(long, env = "HASHU_HOME_SOLO_UPSTREAM", default_value = hashu_proxy::home::DEFAULT_SOLO_UPSTREAM)]
    pub home_solo_upstream: String,
    /// Pool hosts a miner may name with `pool=` in its password,
    /// comma-separated. Empty turns `pool=` off.
    #[arg(long, env = "HASHU_HOME_POOLS", default_value_t = hashu_proxy::home::DEFAULT_ALLOWED_HOSTS.join(","))]
    pub home_pools: String,
    /// Turn home pools off: every miner idles on the default pool, as
    /// before, and new connections are placed without waiting for their
    /// authorize.
    #[arg(long, env = "HASHU_HOME_POOLS_OFF")]
    pub home_pools_off: bool,
    /// SHA-256 (hex) of the operator's rig secret. A rig with
    /// `pw=<secret>` in its password is one of Hashu's own rigs whatever its
    /// user is. When set, only Hashu's rigs are borrowed for this mint's
    /// redemptions; other rigs idle where they chose (`pool=`, their
    /// mainnet address, or the default pool) and are never borrowed.
    /// Unset (and no --operator-worker): every rig may be borrowed.
    #[arg(long, env = "HASHU_OPERATOR_SECRET_SHA256")]
    pub operator_secret_sha256: Option<String>,
    /// Deprecated, use --operator-secret-sha256: users equal to this or
    /// starting with `<it>.` are also Hashu's own rigs.
    #[arg(long, env = "HASHU_OPERATOR_WORKER")]
    pub operator_worker: Option<String>,
    /// Registered suppliers (JSON, see `hashu_proxy::suppliers`): rigs
    /// authorizing as `<name>.<rig>` with `pw=<secret>` fill only orders
    /// for supplier `<name>`. Re-read when it changes. Unset: none.
    #[arg(long, env = "HASHU_SUPPLIERS_FILE")]
    pub suppliers_file: Option<std::path::PathBuf>,
}

impl HomePoolArgs {
    /// The supplier registry from `--suppliers-file`, empty if unset.
    pub fn registry(&self) -> Arc<hashu_proxy::suppliers::SupplierRegistry> {
        use hashu_proxy::suppliers::SupplierRegistry;
        Arc::new(match &self.suppliers_file {
            Some(p) if !p.as_os_str().is_empty() => SupplierRegistry::from_file(p),
            _ => SupplierRegistry::empty(),
        })
    }
}

impl HomePoolArgs {
    pub fn config(&self) -> Result<hashu_proxy::home::HomeConfig> {
        use hashu_proxy::home::HomeConfig;
        let operator_worker = self
            .operator_worker
            .as_deref()
            .map(str::trim)
            .filter(|w| !w.is_empty())
            .map(str::to_string);
        if operator_worker.is_some() {
            tracing::warn!("HASHU_OPERATOR_WORKER is deprecated and no longer marks rigs as yours: give every rig pw=<secret> and set HASHU_OPERATOR_SECRET_SHA256 to its SHA-256");
        }
        let operator_secret_sha256 = match self
            .operator_secret_sha256
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            Some(h) if h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()) => {
                Some(h.to_ascii_lowercase())
            }
            Some(_) => anyhow::bail!(
                "HASHU_OPERATOR_SECRET_SHA256 must be 64 hex characters (printf %s '<secret>' | sha256sum)"
            ),
            None => None,
        };
        if operator_worker.is_some() && operator_secret_sha256.is_none() {
            tracing::warn!("HASHU_OPERATOR_WORKER is set without HASHU_OPERATOR_SECRET_SHA256: no rig fills this mint's orders until rigs send pw=<secret>");
        }
        if self.home_pools_off {
            return Ok(HomeConfig {
                operator_secret_sha256,
                operator_worker,
                ..HomeConfig::off()
            });
        }
        let solo = self.home_solo_upstream.trim();
        let solo_upstream = if solo.is_empty() || solo.eq_ignore_ascii_case("off") {
            None
        } else {
            Some(normalize_upstream(solo).with_context(|| {
                format!("--home-solo-upstream must be host:port or a stratum URL (got {solo})")
            })?)
        };
        let allowed_hosts = self
            .home_pools
            .split(',')
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        Ok(HomeConfig {
            solo_upstream,
            allowed_hosts,
            operator_secret_sha256,
            operator_secret_previous_sha256: None,
            operator_worker,
            rental_secret_sha256: None,
        })
    }
}

pub async fn run(cmd: ProxyCmd) -> Result<()> {
    match cmd.action {
        ProxyAction::Run(args) => run_listener_cmd(args).await,
    }
}

async fn run_listener_cmd(args: RunArgs) -> Result<()> {
    let Some(upstream) = normalize_upstream(&args.upstream) else {
        anyhow::bail!(
            "upstream must include a port (got {}); e.g. stratum+tcp://pool.example.com:3333 or stratum+ssl://pool.example.com:1300",
            args.upstream
        );
    };
    // The ledger is empty until a mint in this process opens redemptions
    // in it; until then every miner goes to the default upstream.
    let ledger = Arc::new(RedemptionLedger::new());
    let router = Arc::new(
        Router::new(upstream, ledger.clone())
            .with_switch_mode(args.switch_mode)
            .with_private_pools(args.allow_private_pools)
            .with_home_pools(args.home.config()?)
            .with_suppliers(args.home.registry()),
    );
    // The router is also the binding: shares credit the redemption the
    // connection was routed to.
    let crediter = Arc::new(ShareCrediter::new(ledger));
    let audit = crediter.audit().clone();
    let credit = CreditContext::new(crediter, router.clone());
    let metrics = Arc::new(ProxyMetrics::default());

    if let Some(bind) = args.control_bind {
        let state = ControlState {
            ledger: router.ledger().clone(),
            metrics: metrics.clone(),
            default_upstream: router.default_upstream().to_string(),
            audit,
            allow_open: args.control_allow_open,
            router: Some(router.clone()),
        };
        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .with_context(|| format!("bind control API on {bind}"))?;
        tracing::info!(%bind, allow_open = args.control_allow_open, "control API listening");
        tokio::spawn(async move {
            if let Err(e) = serve_control(listener, state).await {
                tracing::error!(error = %e, "control API stopped");
            }
        });
    }

    if args.metrics_interval > 0 {
        let m = metrics.clone();
        let interval = Duration::from_secs(args.metrics_interval);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.tick().await; // skip initial immediate tick
            loop {
                tick.tick().await;
                let s = m.snapshot();
                tracing::info!(
                    connections = s.connections_accepted,
                    submitted = s.shares_submitted,
                    accepted = s.shares_accepted,
                    rejected = s.shares_rejected,
                    committed = s.shares_committed,
                    credited = s.shares_credited,
                    "proxy metrics",
                );
            }
        });
    }

    run_routed_listener(
        args.bind,
        router,
        metrics,
        Some(credit),
        // Reconcile tick: how soon a new redemption starts moving miners.
        Duration::from_millis(250),
    )
    .await
    .context("listener loop")
}
