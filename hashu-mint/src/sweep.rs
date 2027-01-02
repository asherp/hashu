//! Ehash sweeps: a redemption to an ehash pool (Hashpool) mined to the
//! mine's own key there, the ehash passed on to the redeemer.
//!
//! A new key earns nothing for its first minutes at Hashpool. A wallet that
//! mines straight to its own key pays that once per key; mined to the mine's
//! one sweep key, it is paid once for every redeemer. The redeemer names
//! the pool's mint and a 32-byte secret in the melt request (`ehash_sweep`);
//! the mine mines its work to `<sweep key>.<worker>` and, as the pool pays,
//! swaps the redeemer's part into outputs only that secret can rebuild,
//! locked to the redeemer's key (see [`crate::hashpool::plan_sweep`]). The
//! wallet fetches them from the pool itself: the mine never holds them.
//!
//! The melter only asks a [`Sweeper`] (the daemon's) where the work goes and
//! tells it what opened; the sweeper does the rest.

use hashu_core::redemption::RedemptionId;
use serde::{Deserialize, Serialize};

/// `ehash_sweep` in a hashrate melt request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepRequest {
    /// The ehash pool's mint (http(s)), one the mine lists in its melt
    /// settings' `ehash_sweep`.
    pub mint: String,
    /// 32 bytes, lowercase hex: the seed of the redeemer's outputs.
    pub secret: String,
}

impl SweepRequest {
    /// Shape only: what [`Sweeper::check`] can't tell.
    pub fn parse(&self, worker_name: &str) -> Result<(), String> {
        if self.secret.len() != 64
            || !self
                .secret
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("ehash_sweep.secret must be 64 lowercase hex characters".into());
        }
        holder_pubkey(worker_name)
            .map(|_| ())
            .ok_or_else(|| "ehash_sweep needs worker_name <pubkey>.<worker>".into())
    }

    /// The secret as bytes. `None` if it isn't 64 hex characters.
    pub fn seed(&self) -> Option<[u8; 32]> {
        hex::decode(&self.secret).ok()?.try_into().ok()
    }
}

/// The redeemer's key at the pool: the part of `worker_name` before the
/// first dot, a compressed public key in hex (lowercase).
pub fn holder_pubkey(worker_name: &str) -> Option<String> {
    let pub_hex = worker_name.split('.').next()?.to_ascii_lowercase();
    (pub_hex.len() == 66 && pub_hex.parse::<cdk::nuts::PublicKey>().is_ok()).then_some(pub_hex)
}

/// The worker after the key in `worker_name` (`None` without one).
pub fn worker_suffix(worker_name: &str) -> Option<&str> {
    worker_name
        .split_once('.')
        .map(|(_, w)| w)
        .filter(|w| !w.is_empty())
}

/// The host of `url` (any scheme), lowercase.
pub fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest
        .split(['/', ':', '?', '#'])
        .next()?
        .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Whether `a` and `b` share their last two DNS labels
/// (`mint.hashpool.dev`, `stratum.hashpool.dev`).
pub fn same_site(a: &str, b: &str) -> bool {
    fn site(h: &str) -> Option<String> {
        let labels: Vec<&str> = h.split('.').filter(|l| !l.is_empty()).collect();
        (labels.len() >= 2).then(|| labels[labels.len() - 2..].join("."))
    }
    matches!((site(a), site(b)), (Some(x), Some(y)) if x == y)
}

/// The daemon's side of sweeps.
pub trait Sweeper: Send + Sync + std::fmt::Debug {
    /// The ehash pool mints the mine sweeps from now (normalized URLs).
    fn mints(&self) -> Vec<String>;
    /// Why the mine won't sweep `req` to `pool_url`, if it won't.
    fn check(&self, req: &SweepRequest, pool_url: &str, worker_name: &str) -> Result<(), String>;
    /// The worker the mine mines a sweep of `worker_name` at `mint` as.
    fn worker(&self, mint: &str, worker_name: &str) -> Result<String, String>;
    /// Redemption `id` will sweep: remember whose it is. Called before it
    /// opens.
    fn opened(&self, id: RedemptionId, req: &SweepRequest, worker_name: &str);
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUB: &str = "02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn valid_pub() -> String {
        let k = cdk::nuts::SecretKey::generate();
        k.public_key().to_hex()
    }

    #[test]
    fn the_holder_key_is_the_worker_names_first_part() {
        let p = valid_pub();
        assert_eq!(holder_pubkey(&format!("{p}.rig")), Some(p.clone()));
        assert_eq!(holder_pubkey(&p.to_uppercase()), Some(p.clone()));
        assert_eq!(holder_pubkey("alice.rig"), None);
        assert_eq!(holder_pubkey(&format!("{}.rig", &PUB[..64])), None);
        assert_eq!(worker_suffix(&format!("{p}.rig")), Some("rig"));
        assert_eq!(worker_suffix(&p), None);
        assert_eq!(worker_suffix(&format!("{p}.")), None);
    }

    #[test]
    fn requests_need_a_hex_secret_and_a_key_worker() {
        let p = valid_pub();
        let ok = SweepRequest {
            mint: "https://mint.hashpool.dev".into(),
            secret: "ab".repeat(32),
        };
        assert!(ok.parse(&format!("{p}.rig")).is_ok());
        assert_eq!(ok.seed(), Some([0xab; 32]));
        assert!(ok.parse("rig").is_err());
        let bad = SweepRequest {
            secret: "AB".repeat(32),
            ..ok.clone()
        };
        assert!(bad.parse(&format!("{p}.rig")).is_err());
        let short = SweepRequest {
            secret: "ab".into(),
            ..ok
        };
        assert!(short.parse(&format!("{p}.rig")).is_err());
        assert_eq!(short.seed(), None);
    }

    #[test]
    fn hosts_match_on_their_site() {
        assert_eq!(
            host_of("stratum+ssl://Stratum.Hashpool.dev:34255").as_deref(),
            Some("stratum.hashpool.dev")
        );
        assert_eq!(
            host_of("https://mint.hashpool.dev/").as_deref(),
            Some("mint.hashpool.dev")
        );
        assert_eq!(host_of("https://"), None);
        assert!(same_site("mint.hashpool.dev", "stratum.hashpool.dev"));
        assert!(!same_site("mint.hashpool.dev", "stratum.evil.dev"));
        assert!(!same_site("localhost", "localhost"));
    }
}
