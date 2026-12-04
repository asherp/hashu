//! Dialing upstream pools, over plain TCP, TLS or Stratum V2.
//!
//! An upstream is kept as a string so routes stay cheap to clone and easy
//! to log: `host:port` for plain TCP, `tls://host:port` for TLS, and
//! `sv2://host:port/<authority key>` for Stratum V2 (see [`crate::sv2`]).
//! [`normalize_upstream`] turns a user-facing pool URL
//! (`stratum+tcp://…`, `stratum+ssl://…`, `stratum2+tcp://…`) into that
//! form, and [`dial`] opens it. Every dialed upstream speaks Stratum V1
//! lines to the caller; an SV2 one is translated.
//!
//! TLS verifies the pool's certificate against the Mozilla roots bundled
//! by `webpki-roots`, with the URL's host as the server name. A pool with a
//! self-signed or expired certificate fails the handshake, which the
//! router treats like an unreachable pool (fallback to the default pool).

use std::io;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// Prefix [`normalize_upstream`] puts on a TLS upstream.
pub const TLS_PREFIX: &str = "tls://";

/// How long [`dial`] waits for the TCP connect plus TLS handshake.
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// A connected pool socket: plain TCP or TLS over TCP.
pub trait PoolIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> PoolIo for T {}

/// Boxed pool socket returned by [`dial`].
pub type PoolStream = Box<dyn PoolIo>;

/// Turn a pool URL into a dialable upstream: `host:port` for
/// `stratum+tcp://`, `stratum://` or a bare `host:port`, and
/// `tls://host:port` for `stratum+ssl://`, `stratum+tcps://` or `tls://`,
/// and `sv2://host:port/<key>` for `stratum2+tcp://host[:port]/<key>`
/// (see [`crate::sv2::normalize`]). `None` if there is no port, the port is
/// not a number, or there is a path (other than an SV2 authority key).
pub fn normalize_upstream(url: &str) -> Option<String> {
    let url = url.trim();
    if url.starts_with("stratum2+tcp://") || crate::sv2::is_sv2(url) {
        return crate::sv2::normalize(url);
    }
    let (tls, rest) = if let Some(r) = url
        .strip_prefix("stratum+ssl://")
        .or_else(|| url.strip_prefix("stratum+tcps://"))
        .or_else(|| url.strip_prefix(TLS_PREFIX))
    {
        (true, r)
    } else if let Some(r) = url
        .strip_prefix("stratum+tcp://")
        .or_else(|| url.strip_prefix("stratum://"))
    {
        (false, r)
    } else if url.contains("://") {
        return None;
    } else {
        (false, url)
    };
    if rest.contains('/') {
        return None;
    }
    let (host, port) = rest.rsplit_once(':')?;
    if host.is_empty() || port.parse::<u16>().ok()? == 0 {
        return None;
    }
    Some(if tls {
        format!("{TLS_PREFIX}{rest}")
    } else {
        rest.to_string()
    })
}

/// Whether `upstream` (as produced by [`normalize_upstream`]) is TLS.
pub fn is_tls(upstream: &str) -> bool {
    upstream.starts_with(TLS_PREFIX)
}

/// Which addresses a dial may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Reach {
    /// Any address: pools the operator configured.
    Any,
    /// Only public addresses: pools a buyer or a visitor named, so they
    /// can't make the mine connect into its own network. The host is
    /// resolved once and the checked address is the one dialed, so a DNS
    /// answer that changes between check and connect can't slip past.
    #[default]
    PublicOnly,
}

/// Connect to `upstream`, doing the TLS handshake for a `tls://` one.
/// Fails after [`DIAL_TIMEOUT`].
pub async fn dial(upstream: &str) -> io::Result<PoolStream> {
    dial_with(upstream, default_tls_config()).await
}

/// [`dial`] limited to what `reach` allows.
pub async fn dial_reach(upstream: &str, reach: Reach) -> io::Result<PoolStream> {
    dial_with_reach(upstream, default_tls_config(), reach).await
}

/// Like [`dial`], with an explicit TLS client config (tests trust a local
/// CA this way).
pub async fn dial_with(upstream: &str, tls: Arc<ClientConfig>) -> io::Result<PoolStream> {
    dial_with_reach(upstream, tls, Reach::Any).await
}

/// [`dial_with`] limited to what `reach` allows.
pub async fn dial_with_reach(
    upstream: &str,
    tls: Arc<ClientConfig>,
    reach: Reach,
) -> io::Result<PoolStream> {
    tokio::time::timeout(DIAL_TIMEOUT, dial_inner(upstream, tls, reach))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("dial {upstream}: timed out after {DIAL_TIMEOUT:?}"),
            )
        })?
}

async fn dial_inner(
    upstream: &str,
    tls: Arc<ClientConfig>,
    reach: Reach,
) -> io::Result<PoolStream> {
    if crate::sv2::is_sv2(upstream) {
        return crate::sv2::dial_reach(upstream, reach).await;
    }
    let Some(addr) = upstream.strip_prefix(TLS_PREFIX) else {
        let tcp = connect_tcp(upstream, reach).await?;
        tcp.set_nodelay(true).ok();
        return Ok(Box::new(tcp));
    };
    let host = host_of(addr);
    let name = ServerName::try_from(host.to_string()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("bad TLS server name {host:?}: {e}"),
        )
    })?;
    let tcp = connect_tcp(addr, reach).await?;
    tcp.set_nodelay(true).ok();
    let stream = TlsConnector::from(tls).connect(name, tcp).await?;
    Ok(Box::new(stream))
}

/// TCP connect to `host:port`. With [`Reach::PublicOnly`], every address
/// the host resolves to must be public, and only those resolved addresses
/// are dialed.
pub(crate) async fn connect_tcp(addr: &str, reach: Reach) -> io::Result<TcpStream> {
    if reach == Reach::Any {
        return TcpStream::connect(addr).await;
    }
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host(addr).await?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{addr} does not resolve"),
        ));
    }
    if let Some(a) = addrs.iter().find(|a| !is_public_ip(a.ip())) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{addr} resolves to {}, which is not a public address",
                a.ip()
            ),
        ));
    }
    TcpStream::connect(&addrs[..]).await
}

/// Not loopback, private, link-local, shared (CGNAT), multicast,
/// documentation, benchmarking, reserved or unspecified. An IPv4 address
/// carried inside IPv6 (mapped, IPv4-compatible, NAT64, 6to4) is judged as
/// that IPv4 address.
pub fn is_public_ip(ip: std::net::IpAddr) -> bool {
    use std::net::{IpAddr, Ipv4Addr};
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || (o[0] == 198 && (o[1] & 0xfe) == 18)
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let s = v6.segments();
            let v4_in = |hi: u16, lo: u16| {
                is_public_ip(IpAddr::V4(Ipv4Addr::from(
                    (u32::from(hi) << 16) | u32::from(lo),
                )))
            };
            if s[..6] == [0; 6] && !v6.is_loopback() && !v6.is_unspecified() {
                return v4_in(s[6], s[7]);
            }
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return v4_in(s[6], s[7]);
            }
            if s[0] == 0x2002 {
                return v4_in(s[1], s[2]);
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                // Deprecated site-local, and NAT64 local-use 64:ff9b:1::/48.
                || (s[0] & 0xffc0) == 0xfec0
                || (s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1)
                // Discard-only 100::/64.
                || (s[0] == 0x100 && s[1..4] == [0; 3])
                || (s[0] == 0x2001 && s[1] == 0x0db8))
        }
    }
}

/// Host part of `host:port`, without brackets for an IPv6 literal.
fn host_of(addr: &str) -> &str {
    let host = addr.rsplit_once(':').map_or(addr, |(h, _)| h);
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

/// TLS client config trusting the `webpki-roots` Mozilla bundle. Built once.
pub fn default_tls_config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Arc::new(client_config(roots))
        })
        .clone()
}

/// TLS 1.2 or 1.3 client config with the `ring` provider and `roots`.
/// Pinning the provider avoids depending on a process-wide default, which
/// rustls refuses to guess when more than one is compiled in.
// rustls 0.23.48 deprecates ring's provider for lacking post-quantum key
// exchange; upstream pools speak classical TLS, so ring stays for now.
#[allow(deprecated)]
pub fn client_config(roots: rustls::RootCertStore) -> ClientConfig {
    ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    const CA: &[u8] = include_bytes!("../tests/fixtures/test-ca.pem");
    const CERT: &[u8] = include_bytes!("../tests/fixtures/pool-cert.pem");
    const KEY: &[u8] = include_bytes!("../tests/fixtures/pool-key.pem");

    /// A buyer-named pool is dialed only on a public address, over every
    /// transport; the operator's own pools may be anywhere.
    #[tokio::test]
    async fn public_only_dials_refuse_the_mines_own_network() {
        let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = local.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let _ = local.accept().await;
            }
        });
        let plain = addr.to_string();
        assert!(dial_reach(&plain, Reach::Any).await.is_ok());
        assert_eq!(Reach::default(), Reach::PublicOnly);
        let sv2 = format!("sv2://{plain}/9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72");
        for up in [
            plain.clone(),
            format!("localhost:{}", addr.port()),
            format!("tls://{plain}"),
            sv2,
            format!("[::ffff:127.0.0.1]:{}", addr.port()),
        ] {
            let e = dial_reach(&up, Reach::PublicOnly)
                .await
                .err()
                .unwrap_or_else(|| panic!("{up} was dialed"));
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{up}: {e}");
            assert!(e.to_string().contains("not a public address"), "{e}");
        }
        // A name that resolves nowhere isn't dialed either.
        assert!(dial_reach("no-such-pool.invalid:3333", Reach::PublicOnly)
            .await
            .is_err());
    }

    #[test]
    fn ipv4_inside_ipv6_is_judged_as_ipv4() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        for a in ["::10.0.0.1", "64:ff9b::7f00:1", "2002:a00:1::", "fec0::1"] {
            assert!(!is_public_ip(ip(a)), "{a}");
        }
        for a in ["1.1.1.1", "::1.1.1.1", "2606:4700::1111"] {
            assert!(is_public_ip(ip(a)), "{a}");
        }
    }

    #[test]
    fn normalizes_pool_urls() {
        let n = |s| normalize_upstream(s);
        assert_eq!(
            n("stratum+tcp://p.example:3333").as_deref(),
            Some("p.example:3333")
        );
        assert_eq!(
            n("stratum://p.example:3333").as_deref(),
            Some("p.example:3333")
        );
        assert_eq!(n("p.example:3333").as_deref(), Some("p.example:3333"));
        assert_eq!(
            n("stratum+ssl://btcssl.f2pool.com:1300").as_deref(),
            Some("tls://btcssl.f2pool.com:1300")
        );
        assert_eq!(n("stratum+tcps://p:443").as_deref(), Some("tls://p:443"));
        assert_eq!(n("tls://p:443").as_deref(), Some("tls://p:443"));
        // Refused: no port, bad port, path, other schemes.
        assert_eq!(n("stratum+tcp://noport"), None);
        assert_eq!(n("stratum+ssl://noport"), None);
        assert_eq!(n("stratum+tcp://p:0"), None);
        assert_eq!(n("stratum+tcp://p:x"), None);
        assert_eq!(n("stratum+tcp://p:3333/key"), None);
        // SV2 needs a valid authority key (see `crate::sv2`).
        assert_eq!(n("stratum2+tcp://stratum.braiins.com:3333/abc"), None);
        assert_eq!(n("https://p:443"), None);
        assert_eq!(n(":3333"), None);
    }

    #[test]
    fn host_of_strips_port_and_brackets() {
        assert_eq!(host_of("pool.example:1300"), "pool.example");
        assert_eq!(host_of("[::1]:1300"), "::1");
        assert_eq!(host_of("127.0.0.1:1300"), "127.0.0.1");
    }

    fn test_ca_config() -> Arc<ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        for c in CertificateDer::pem_slice_iter(CA) {
            roots.add(c.unwrap()).unwrap();
        }
        Arc::new(client_config(roots))
    }

    /// TLS echo server on 127.0.0.1: reads one line, writes it back.
    async fn tls_echo_pool() -> std::net::SocketAddr {
        let certs: Vec<_> = CertificateDer::pem_slice_iter(CERT)
            .map(|c| c.unwrap())
            .collect();
        let key = PrivateKeyDer::from_pem_slice(KEY).unwrap();
        #[allow(deprecated)]
        let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(cfg));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(sock).await else {
                        return;
                    };
                    let (r, mut w) = tokio::io::split(tls);
                    let mut line = String::new();
                    BufReader::new(r).read_line(&mut line).await.unwrap();
                    w.write_all(line.as_bytes()).await.unwrap();
                    w.flush().await.unwrap();
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn dials_tls_pool_with_trusted_cert() {
        let addr = tls_echo_pool().await;
        let upstream = format!("tls://localhost:{}", addr.port());
        let s = dial_with(&upstream, test_ca_config()).await.unwrap();
        let (r, mut w) = tokio::io::split(s);
        w.write_all(b"{\"id\":1}\n").await.unwrap();
        let mut line = String::new();
        BufReader::new(r).read_line(&mut line).await.unwrap();
        assert_eq!(line, "{\"id\":1}\n");
    }

    #[tokio::test]
    async fn refuses_untrusted_cert() {
        let addr = tls_echo_pool().await;
        let upstream = format!("tls://localhost:{}", addr.port());
        // The default config trusts only public roots, not the test CA.
        assert!(dial(&upstream).await.is_err());
    }

    #[tokio::test]
    async fn dials_tls_pool_by_ip() {
        let addr = tls_echo_pool().await;
        // The test cert has an IP SAN for 127.0.0.1.
        let upstream = format!("tls://127.0.0.1:{}", addr.port());
        assert!(dial_with(&upstream, test_ca_config()).await.is_ok());
    }
}
