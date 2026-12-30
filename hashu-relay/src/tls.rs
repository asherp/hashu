//! TLS for miners (`stratum+ssl`), on the relay's one Stratum port.
//!
//! The certificate is the mine's own: either a cert/key pair of files, or
//! the one Caddy keeps for the mine's domain in its data directory
//! (`<data>/caddy/certificates/<issuer>/<domain>/<domain>.crt` and
//! `.key`). Caddy renews it every couple of months, so [`watch`] reloads
//! it when the files change, without dropping a connected miner.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use tokio_rustls::TlsAcceptor;

/// Where the certificate comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A PEM certificate chain and its PEM private key.
    Files { cert: PathBuf, key: PathBuf },
    /// Caddy's data directory (`/data` in the Caddy container) and the
    /// domain whose certificate to serve. With several issuers (Let's
    /// Encrypt, ZeroSSL) the newest certificate wins.
    Caddy { data: PathBuf, domain: String },
}

impl Source {
    /// The cert and key files to load now.
    fn files(&self) -> Result<(PathBuf, PathBuf)> {
        match self {
            Source::Files { cert, key } => Ok((cert.clone(), key.clone())),
            Source::Caddy { data, domain } => newest_caddy_cert(data, domain),
        }
    }
}

fn newest_caddy_cert(data: &Path, domain: &str) -> Result<(PathBuf, PathBuf)> {
    let root = data.join("caddy").join("certificates");
    let issuers = std::fs::read_dir(&root).with_context(|| format!("read {}", root.display()))?;
    let mut best: Option<(SystemTime, PathBuf, PathBuf)> = None;
    for issuer in issuers.flatten() {
        let dir = issuer.path().join(domain);
        let cert = dir.join(format!("{domain}.crt"));
        let key = dir.join(format!("{domain}.key"));
        let Ok(modified) = std::fs::metadata(&cert).and_then(|m| m.modified()) else {
            continue;
        };
        if !key.exists() {
            continue;
        }
        if best.as_ref().is_none_or(|(t, _, _)| modified > *t) {
            best = Some((modified, cert, key));
        }
    }
    match best {
        Some((_, cert, key)) => Ok((cert, key)),
        None => bail!("no certificate for {domain} under {}", root.display()),
    }
}

/// What a loaded certificate was read from, to notice a renewal.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    cert: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
}

impl Stamp {
    fn of(cert: &Path, key: &Path) -> Result<Self> {
        let m = std::fs::metadata(cert).with_context(|| format!("read {}", cert.display()))?;
        let k = std::fs::metadata(key).with_context(|| format!("read {}", key.display()))?;
        Ok(Self {
            cert: cert.to_path_buf(),
            modified: m.modified().ok().max(k.modified().ok()),
            len: m.len() + k.len(),
        })
    }
}

/// The certificate the relay serves, reloadable. Until one loads, TLS
/// handshakes fail and plain Stratum keeps working.
#[derive(Debug)]
pub struct Certs {
    source: Source,
    current: RwLock<Option<(Arc<CertifiedKey>, Stamp)>>,
}

impl Certs {
    pub fn new(source: Source) -> Self {
        Self {
            source,
            current: RwLock::new(None),
        }
    }

    /// Load the certificate if it is new or changed. `Ok(true)`: a new
    /// one is now served. On error the previous one stays.
    pub fn reload(&self) -> Result<bool> {
        let (cert, key) = self.source.files()?;
        let stamp = Stamp::of(&cert, &key)?;
        if self
            .current
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|(_, s)| *s == stamp)
        {
            return Ok(false);
        }
        let loaded = load(&cert, &key)?;
        *self.current.write().unwrap() = Some((Arc::new(loaded), stamp));
        Ok(true)
    }

    /// Whether a certificate is loaded.
    pub fn loaded(&self) -> bool {
        self.current.read().unwrap().is_some()
    }
}

impl ResolvesServerCert for Certs {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.current
            .read()
            .unwrap()
            .as_ref()
            .map(|(k, _)| k.clone())
    }
}

fn load(cert: &Path, key: &Path) -> Result<CertifiedKey> {
    let chain = CertificateDer::pem_file_iter(cert)
        .with_context(|| format!("read {}", cert.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("parse {}", cert.display()))?;
    if chain.is_empty() {
        bail!("no certificate in {}", cert.display());
    }
    let key =
        PrivateKeyDer::from_pem_file(key).with_context(|| format!("parse {}", key.display()))?;
    let signer = provider()
        .key_provider
        .load_private_key(key)
        .context("unsupported private key")?;
    let ck = CertifiedKey::new(chain, signer);
    ck.keys_match().context("certificate and key don't match")?;
    Ok(ck)
}

// ring, as hashu-proxy uses (no aws-lc build in the image).
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// TLS settings for [`crate::Config::tls`].
#[derive(Clone)]
pub struct Tls {
    certs: Arc<Certs>,
    acceptor: TlsAcceptor,
}

impl std::fmt::Debug for Tls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tls").field("certs", &self.certs).finish()
    }
}

impl Tls {
    /// Serve the certificates in `certs` (TLS 1.2 and 1.3).
    pub fn new(certs: Arc<Certs>) -> Self {
        let cfg = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions")
            .with_no_client_auth()
            .with_cert_resolver(certs.clone());
        Self {
            certs,
            acceptor: TlsAcceptor::from(Arc::new(cfg)),
        }
    }

    pub fn certs(&self) -> &Arc<Certs> {
        &self.certs
    }

    pub(crate) fn acceptor(&self) -> &TlsAcceptor {
        &self.acceptor
    }
}

/// Reload `certs` every `every`, logging what changed. Runs forever.
pub async fn watch(certs: Arc<Certs>, every: Duration) {
    loop {
        check(&certs);
        tokio::time::sleep(every).await;
    }
}

/// One reload, logged.
pub fn check(certs: &Certs) {
    match certs.reload() {
        Ok(true) => tracing::info!("TLS certificate loaded"),
        Ok(false) => {}
        Err(e) if certs.loaded() => {
            tracing::warn!(error = %format!("{e:#}"), "TLS certificate reload failed; keeping the loaded one")
        }
        Err(e) => tracing::warn!(
            error = %format!("{e:#}"),
            "no TLS certificate yet; plain Stratum only until one loads"
        ),
    }
}
