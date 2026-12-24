//! Which pools a mine redeems to (`HASHU_REDEEM_POOLS`).
//!
//! A redemption sends the mine's rigs to whatever pool the redeemer names.
//! A pool that leads back into a Hashu mine loops the hashrate: the same
//! work is counted twice, or a redemption never fills. Limiting
//! redemptions to known public pools closes that door before any rig is
//! moved. The check runs when a redemption is quoted, when its redeemer
//! changes pools, on redemption payment requests and on pool checks.
//!
//! Unset or empty: any pool. Otherwise a comma-separated list of entries:
//! - `known`: the public pools in the redeem guides ([`KNOWN_POOL_HOSTS`]),
//! - `host`: that host on any port,
//! - `host:port`: that host on that port only.
//!
//! Entries may also be written as pool URLs (`stratum+ssl://host:port`).

use std::fmt;

/// Hosts of the pools in the redeem guides (`docs/redeem/`) and the
/// wallet's pool list. `known` in `HASHU_REDEEM_POOLS` stands for them.
pub const KNOWN_POOL_HOSTS: &[&str] = &[
    // OCEAN
    "mine.ocean.xyz",
    // Braiins Pool (TLS, Stratum V2, plain) and Braiins Solo
    "stratum.braiins.com",
    "solo.stratum.braiins.com",
    // ViaBTC
    "btc.viabtc.io",
    // F2Pool (plain, TLS)
    "btc.f2pool.com",
    "btcssl.f2pool.com",
    // Foundry USA
    "btc.foundryusapool.com",
    // solo.ckpool.org (also Rigly Block Party)
    "solo.ckpool.org",
    "eusolo.ckpool.org",
    "ausolo.ckpool.org",
    // public-pool.io
    "public-pool.io",
    // Hashpool
    "stratum.hashpool.dev",
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    host: String,
    port: Option<u16>,
}

/// The pools redemptions may go to. The default allows any pool.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolAllowlist {
    /// `None`: any pool.
    entries: Option<Vec<Entry>>,
}

/// A `HASHU_REDEEM_POOLS` entry that isn't `known`, a host or host:port.
#[derive(Debug, PartialEq, Eq)]
pub struct BadEntry(pub String);

impl fmt::Display for BadEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "HASHU_REDEEM_POOLS entry {:?} must be `known`, a host or host:port",
            self.0
        )
    }
}

impl std::error::Error for BadEntry {}

impl PoolAllowlist {
    /// Any pool.
    pub fn any() -> Self {
        Self::default()
    }

    /// Parse `HASHU_REDEEM_POOLS`. Blank: any pool.
    pub fn parse(spec: &str) -> Result<Self, BadEntry> {
        let mut entries = Vec::new();
        for raw in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if raw.eq_ignore_ascii_case("known") {
                entries.extend(KNOWN_POOL_HOSTS.iter().map(|h| Entry {
                    host: (*h).to_string(),
                    port: None,
                }));
                continue;
            }
            let (host, port) = host_port(raw).ok_or_else(|| BadEntry(raw.to_string()))?;
            entries.push(Entry { host, port });
        }
        if entries.is_empty() {
            return Ok(Self::any());
        }
        entries.dedup();
        Ok(Self {
            entries: Some(entries),
        })
    }

    /// Whether only listed pools are allowed.
    pub fn is_limited(&self) -> bool {
        self.entries.is_some()
    }

    /// Whether a redemption may go to `pool_url`.
    pub fn allows(&self, pool_url: &str) -> bool {
        let Some(entries) = &self.entries else {
            return true;
        };
        let Some((host, port)) = host_port(pool_url) else {
            return false;
        };
        entries
            .iter()
            .any(|e| e.host == host && e.port.is_none_or(|p| Some(p) == port))
    }

    /// The first of `urls` this list refuses.
    pub fn first_refused<'a>(&self, urls: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
        urls.into_iter().find(|u| !self.allows(u))
    }

    /// The listed pools as `host` or `host:port`, for mine info. `None`:
    /// any pool.
    pub fn listed(&self) -> Option<Vec<String>> {
        self.entries.as_ref().map(|es| {
            es.iter()
                .map(|e| match e.port {
                    Some(p) => format!("{}:{p}", e.host),
                    None => e.host.clone(),
                })
                .collect()
        })
    }
}

/// Why a mine refuses `pool_url`.
pub fn unlisted_refusal(pool_url: &str) -> String {
    let host = host_port(pool_url).map_or_else(|| pool_url.to_string(), |(h, _)| h);
    format!("this mine doesn't redeem to {host}; ask the mine to add it")
}

/// Lowercase host and port of `host[:port]`, optionally behind a scheme
/// and followed by a path (a Stratum V2 key).
fn host_port(s: &str) -> Option<(String, Option<u16>)> {
    let rest = s.split_once("://").map_or(s, |(_, r)| r);
    let hostport = rest.split('/').next().unwrap_or_default();
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, after) = v6.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p.parse::<u16>().ok()?),
            None if after.is_empty() => None,
            None => return None,
        };
        (h, port)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h, Some(p.parse::<u16>().ok()?)),
            None => (hostport, None),
        }
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host.contains(|c: char| c.is_whitespace() || c == '@' || c == '?' || c == '#')
    {
        return None;
    }
    Some((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_allows_any_pool() {
        for spec in ["", "  ", " , "] {
            let l = PoolAllowlist::parse(spec).unwrap();
            assert!(!l.is_limited());
            assert!(l.allows("stratum+tcp://anything.example:3333"));
            assert_eq!(l.listed(), None);
        }
        assert!(PoolAllowlist::any().allows("nonsense"));
    }

    #[test]
    fn known_covers_the_guides_pools() {
        let l = PoolAllowlist::parse("known").unwrap();
        assert!(l.is_limited());
        for url in [
            "stratum+tcp://mine.ocean.xyz:3334",
            "stratum+ssl://stratum.braiins.com:3443",
            "stratum+ssl://stratum.braiins.com:33443",
            "stratum2+tcp://stratum.braiins.com:3333/9awtMD5KQgvRUh2yFbjVeT7b6hjipWcAsQHd6wEhgtDT9soosna",
            "stratum+tcp://solo.stratum.braiins.com:3333",
            "stratum+tcp://btc.viabtc.io:3333",
            "stratum+tcp://btc.f2pool.com:1314",
            "stratum+ssl://btcssl.f2pool.com:1300",
            "stratum+tcp://btc.foundryusapool.com:3333",
            "stratum+tcp://solo.ckpool.org:3333",
            "stratum+tcp://eusolo.ckpool.org:3333",
            "stratum+ssl://public-pool.io:4333",
            "stratum+tcp://stratum.hashpool.dev:34256",
            "stratum+tcp://Mine.Ocean.XYZ.:3334",
        ] {
            assert!(l.allows(url), "{url}");
        }
        for url in [
            "stratum+tcp://mine.hashu.io:3333",
            "stratum+tcp://evil.mine.ocean.xyz:3334",
            "stratum+tcp://mine.ocean.xyz.evil:3334",
            "stratum+tcp://64.23.252.133:3333",
            "garbage",
        ] {
            assert!(!l.allows(url), "{url}");
        }
        assert_eq!(l.listed().unwrap().len(), KNOWN_POOL_HOSTS.len());
    }

    #[test]
    fn hosts_and_ports_add_to_known() {
        let l = PoolAllowlist::parse(
            "known, my.pool:4444, stratum+ssl://other.pool, [2001:db8::1]:3333",
        )
        .unwrap();
        assert!(l.allows("stratum+tcp://my.pool:4444"));
        assert!(!l.allows("stratum+tcp://my.pool:3333"));
        assert!(l.allows("stratum+tcp://other.pool:1"));
        assert!(l.allows("stratum+tcp://[2001:db8::1]:3333"));
        assert!(!l.allows("stratum+tcp://[2001:db8::1]:3334"));
        assert!(l.allows("stratum+tcp://solo.ckpool.org:3333"));
        let listed = l.listed().unwrap();
        assert!(listed.contains(&"my.pool:4444".to_string()));
        assert!(listed.contains(&"other.pool".to_string()));
        assert!(listed.contains(&"2001:db8::1:3333".to_string()));
    }

    #[test]
    fn without_known_only_named_pools() {
        let l = PoolAllowlist::parse("my.pool").unwrap();
        assert!(l.allows("stratum+tcp://my.pool:3333"));
        assert!(!l.allows("stratum+tcp://solo.ckpool.org:3333"));
        assert_eq!(
            l.first_refused(["stratum+tcp://my.pool:1", "stratum+tcp://x.y:2"]),
            Some("stratum+tcp://x.y:2")
        );
        assert_eq!(l.first_refused(["stratum+tcp://my.pool:1"]), None);
    }

    #[test]
    fn bad_entries_are_refused() {
        for bad in [
            "host:notaport",
            "a b",
            "[::1",
            "[::1]x",
            "user@host",
            ":3333",
        ] {
            let e = PoolAllowlist::parse(bad).unwrap_err();
            assert!(e.to_string().contains("HASHU_REDEEM_POOLS"), "{bad}");
        }
    }

    #[test]
    fn refusal_names_the_host() {
        assert_eq!(
            unlisted_refusal("stratum+tcp://mine.hashu.io:3333"),
            "this mine doesn't redeem to mine.hashu.io; ask the mine to add it"
        );
        assert!(unlisted_refusal("???").contains("???"));
    }
}
