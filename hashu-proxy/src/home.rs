//! Home pools: one public Stratum endpoint for small miners (Bitaxe,
//! NerdQaxe, other AxeOS / ESP-Miner devices).
//!
//! A home miner points at the proxy with the same settings it would use
//! for a solo pool, so the proxy can tell where its hashrate goes while
//! nobody is redeeming:
//!
//! | AxeOS field | Value                       | Home pool                     |
//! |-------------|-----------------------------|-------------------------------|
//! | User        | `bc1q….bitaxe1`             | the solo pool ([`HomeConfig::solo_upstream`], `solo.ckpool.org:3333` by default) |
//! | Password    | `x`                         |                               |
//! | Password    | `pool=public-pool.io:21496` | that pool, if its host is on [`HomeConfig::allowed_hosts`] |
//!
//! The same rule holds for every rig, the operator's own included: a
//! miner whose user is not a Bitcoin address and gives no `pool=` idles
//! on the operator's default pool (`HASHU_UPSTREAM`, worker name passed
//! through).
//!
//! Which orders a rig may fill is a separate question, answered by the
//! `pw=` option: the operator's secret
//! ([`HomeConfig::operator_secret_sha256`]) makes it one of Hashu's own
//! rigs whatever its user is, a registered supplier's secret makes it
//! that supplier's (see [`crate::suppliers`]). While a redemption needs
//! hashrate, the router borrows such a rig (worker name rewritten to the
//! redeemer's), then sends it back to where it idles.
//!
//! `mindiff=N` sets a floor on the difficulty the proxy hands the miner
//! (see [`min_difficulty`]): hashrate bought on a marketplace such as
//! NiceHash arrives as one large connection that refuses work below a
//! minimum difficulty.
//!
//! `jth=17.5` (J/TH) or `w=3250` (watts) states the rig's efficiency (see
//! [`rig_efficiency`] and [`crate::efficiency`]): the mine uses it unless
//! the operator typed a figure for that worker.
//!
//! Other password options (`d=512`, `x`) are kept and passed on; the
//! `pool=`, `pw=`, `mindiff=`, `jth=` and `w=` options are removed before any pool sees
//! the password. A `mindiff=N` becomes `d=N` for the pool, unless the
//! password already gives a `d=`, so pools that read it start there.
//!
//! `pool=` only accepts hosts on an allow-list so a miner can't make the
//! proxy dial arbitrary addresses (such as services on its private
//! network).

use crate::upstream::normalize_upstream;

/// Hosts a miner may name with `pool=` by default: well-known public
/// pools that small miners use.
pub const DEFAULT_ALLOWED_HOSTS: &[&str] = &[
    "solo.ckpool.org",
    "eusolo.ckpool.org",
    "ausolo.ckpool.org",
    "public-pool.io",
    "stratum.braiins.com",
    "mine.ocean.xyz",
];

/// Default solo pool for miners whose user is a mainnet Bitcoin address.
pub const DEFAULT_SOLO_UPSTREAM: &str = "solo.ckpool.org:3333";

/// How home pools are chosen. See the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeConfig {
    /// Upstream (`host:port` or `tls://host:port`) for miners whose user
    /// is a mainnet Bitcoin address; `None` turns address detection off.
    pub solo_upstream: Option<String>,
    /// Hosts a miner may name with `pool=` (lowercase, no port). Empty
    /// turns `pool=` off.
    pub allowed_hosts: Vec<String>,
    /// SHA-256 (lowercase hex) of the operator's rig secret
    /// (`HASHU_OPERATOR_SECRET_SHA256`). A rig whose `pw=` hashes to it is
    /// one of Hashu's own rigs whatever its user is. When this (or the
    /// deprecated [`HomeConfig::operator_worker`]) is set, only Hashu's
    /// rigs are borrowed for the mint's redemptions; every other rig
    /// idles where it chose and is never borrowed. When neither is set
    /// every rig may be borrowed.
    pub operator_secret_sha256: Option<String>,
    /// The operator's previous rig secret's SHA-256, still accepted while
    /// rigs authorized with it are connected, so a new secret can be
    /// rolled out without every rig dropping at once (see
    /// [`crate::router::Router::set_operator_secret`]).
    pub operator_secret_previous_sha256: Option<String>,
    /// Deprecated (`HASHU_OPERATOR_WORKER`): the user prefix of Hashu's
    /// rigs (`<it>.<rig>`), shown by the operator app's "Add worker"
    /// helper. It no longer marks a rig as Hashu's on its own: a rig needs
    /// `pw=` with [`HomeConfig::operator_secret_sha256`]'s secret. While
    /// set, it still keeps every other rig from being borrowed.
    pub operator_worker: Option<String>,
    /// SHA-256 of the password the mine gives its own MRR rentals
    /// (`pw=<it>`): a rig using it counts as Hashu's, like the operator's
    /// rig secret. Set by the mine, never configured by hand.
    pub rental_secret_sha256: Option<String>,
}

impl Default for HomeConfig {
    fn default() -> Self {
        Self {
            solo_upstream: Some(DEFAULT_SOLO_UPSTREAM.to_string()),
            allowed_hosts: DEFAULT_ALLOWED_HOSTS
                .iter()
                .map(|h| h.to_string())
                .collect(),
            operator_secret_sha256: None,
            operator_secret_previous_sha256: None,
            operator_worker: None,
            rental_secret_sha256: None,
        }
    }
}

impl HomeConfig {
    /// No home pools: every miner goes to the operator's default pool.
    pub fn off() -> Self {
        Self {
            solo_upstream: None,
            allowed_hosts: Vec::new(),
            operator_secret_sha256: None,
            operator_secret_previous_sha256: None,
            operator_worker: None,
            rental_secret_sha256: None,
        }
    }

    /// Whether Hashu's own rigs are named (by secret or the deprecated
    /// worker prefix): then only they are borrowed for the mint's orders.
    pub fn has_operator(&self) -> bool {
        self.operator_secret_sha256.is_some()
            || self
                .operator_worker
                .as_deref()
                .is_some_and(|o| !o.is_empty())
    }

    /// How a new rig of the operator's names itself, for the operator
    /// app's "Add worker" helper: `worker_prefix` (the deprecated
    /// [`HomeConfig::operator_worker`], users `<prefix>.<rig>`), whether a
    /// `pw=<secret>` rig secret makes a rig Hashu's (`secret`), and whether
    /// any rig is borrowed (`open`, neither set). Never the secret itself.
    pub fn rig_naming(&self) -> serde_json::Value {
        serde_json::json!({
            "worker_prefix": self.operator_worker.as_deref().filter(|w| !w.is_empty()),
            "secret": self.operator_secret_sha256.is_some(),
            "open": !self.has_operator(),
        })
    }

    /// Whether `secret` (a rig's `pw=`) is the operator's current one.
    pub fn is_operator_secret(&self, secret: Option<&str>) -> bool {
        hash_is(self.operator_secret_sha256.as_deref(), secret)
    }

    /// Whether `secret` is the operator's previous one, still accepted
    /// while a new one rolls out.
    pub fn is_previous_operator_secret(&self, secret: Option<&str>) -> bool {
        hash_is(self.operator_secret_previous_sha256.as_deref(), secret)
    }

    /// Whether `user` matches the deprecated
    /// [`HomeConfig::operator_worker`] prefix.
    pub fn is_operator_worker(&self, user: &str) -> bool {
        let Some(op) = self.operator_worker.as_deref().filter(|o| !o.is_empty()) else {
            return false;
        };
        let user = user.trim();
        user == op
            || user
                .strip_prefix(op)
                .is_some_and(|rest| rest.starts_with('.'))
    }
}

fn hash_is(want: Option<&str>, secret: Option<&str>) -> bool {
    match (want, secret) {
        (Some(want), Some(s)) => crate::suppliers::constant_time_eq(
            &crate::suppliers::secret_hash(s),
            &want.to_ascii_lowercase(),
        ),
        _ => false,
    }
}

/// Where a home miner's hashrate goes while nobody is redeeming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomePool {
    /// Upstream to dial (see [`crate::upstream`]).
    pub upstream: String,
    /// The miner's own user, unchanged.
    pub worker_name: String,
    /// The miner's password without the `pool=` option (`x` if nothing
    /// is left).
    pub worker_password: String,
}

/// Who a miner is, from its `mining.authorize`.
#[derive(Debug, Clone, PartialEq)]
pub struct MinerIdentity {
    /// Supplier key: the user up to the first `.` (a Bitcoin address,
    /// or an account name). Work delivered to redemptions is tallied
    /// under this key.
    pub supplier: String,
    /// The miner's home pool, if it has one.
    pub home: Option<HomePool>,
    /// Why a `pool=` option was ignored, for the log.
    pub refused_pool: Option<String>,
    /// The authorize user, trimmed.
    pub user: String,
    /// It is [`MinerIdentity::operator`] through the operator's previous
    /// secret (see [`HomeConfig::operator_secret_previous_sha256`]).
    pub previous_secret: bool,
    /// One of Hashu's own rigs: its `pw=` is the operator's secret. A
    /// name alone never is: anyone can pick a name, including a pool that
    /// sends a redemption's work back to the mine.
    pub operator: bool,
    /// Its user matches the deprecated [`HomeConfig::operator_worker`]
    /// prefix but it has no operator secret, so it is not Hashu's rig;
    /// for a warning in the log.
    pub named_like_operator: bool,
    /// The `pw=` option: the supplier secret this rig proves its name with
    /// (see [`crate::suppliers`]). Never passed to a pool.
    pub secret: Option<String>,
    /// The `jth=` or `w=` option: the efficiency the rig states for
    /// itself, if in range (see [`rig_efficiency`]). Never passed to a
    /// pool.
    pub efficiency: Option<crate::efficiency::Stated>,
}

/// Why the proxy refuses a miner with nowhere to idle (no home pool and
/// no default pool), sent back as its authorize error.
pub const REFUSE_NO_HOME: &str =
    "no home pool: use a Bitcoin address as the user, or add pool=host:port to the password";

impl MinerIdentity {
    /// Whether this miner may be borrowed to fill the operator's
    /// redemptions.
    pub fn borrowable(&self, cfg: &HomeConfig) -> bool {
        !cfg.has_operator() || self.operator
    }
}

impl MinerIdentity {
    /// Read a miner's identity from its authorize `user` and `password`.
    pub fn from_authorize(user: &str, password: &str, cfg: &HomeConfig) -> Self {
        let user = user.trim();
        let supplier = user.split('.').next().unwrap_or_default().to_string();

        let mut pool: Option<&str> = None;
        let mut secret: Option<String> = None;
        let mut rest: Vec<&str> = Vec::new();
        for opt in password.split(',').map(str::trim).filter(|o| !o.is_empty()) {
            if let Some(p) = opt.strip_prefix("pool=") {
                pool = pool.or(Some(p));
            } else if let Some(pw) = opt.strip_prefix("pw=") {
                secret = secret.or_else(|| Some(pw.to_string()));
            } else if !opt.starts_with(MIN_DIFF_OPTION) && !is_efficiency_option(opt) {
                rest.push(opt);
            }
        }
        let worker_password = pool_password(rest, min_difficulty(password));

        let mut refused_pool = None;
        let upstream = match pool {
            Some(p) => match allowed_upstream(p, cfg) {
                Ok(u) => Some(u),
                Err(why) => {
                    refused_pool = Some(why);
                    None
                }
            },
            None => None,
        }
        .or_else(|| {
            cfg.solo_upstream
                .clone()
                .filter(|_| is_mainnet_address(&supplier))
        });

        let current = cfg.is_operator_secret(secret.as_deref());
        let previous_secret = !current && cfg.is_previous_operator_secret(secret.as_deref());
        let by_secret = current
            || previous_secret
            || hash_is(cfg.rental_secret_sha256.as_deref(), secret.as_deref());
        let named_like_operator = !by_secret && cfg.is_operator_worker(user);
        Self {
            user: user.to_string(),
            previous_secret,
            supplier,
            secret,
            efficiency: rig_efficiency(password),
            operator: by_secret,
            named_like_operator,
            home: upstream.map(|upstream| HomePool {
                upstream,
                worker_name: user.to_string(),
                worker_password,
            }),
            refused_pool,
        }
    }

    /// Read a miner's identity from the `params` of its
    /// `mining.authorize` (`[user, password]`).
    pub fn from_params(params: &serde_json::Value, cfg: &HomeConfig) -> Option<Self> {
        let user = params.get(0)?.as_str()?;
        let password = params.get(1).and_then(|p| p.as_str()).unwrap_or("");
        Some(Self::from_authorize(user, password, cfg))
    }
}

/// Password option that sets the miner's minimum difficulty.
const MIN_DIFF_OPTION: &str = "mindiff=";

/// Password option that states the rig's efficiency, J/TH.
const JTH_OPTION: &str = "jth=";
/// Password option that states the rig's draw, watts.
const WATTS_OPTION: &str = "w=";

fn is_efficiency_option(o: &str) -> bool {
    o.starts_with(JTH_OPTION) || o.starts_with(WATTS_OPTION)
}

/// The efficiency a rig states in its password: `jth=17.5` (J/TH) or
/// `w=3250` (watts, turned into J/TH with its measured rate); `jth=` wins
/// if both are given. `None` if absent, not a number, or out of range (a
/// typo, not a machine), so nothing is assumed.
pub fn rig_efficiency(password: &str) -> Option<crate::efficiency::Stated> {
    use crate::efficiency::Stated;
    let num = |prefix: &str| {
        password
            .split(',')
            .map(str::trim)
            .find_map(|o| o.strip_prefix(prefix))
            .and_then(|v| v.trim().parse::<f64>().ok())
    };
    [
        num(JTH_OPTION).map(Stated::JPerTh),
        num(WATTS_OPTION).map(Stated::Watts),
    ]
    .into_iter()
    .flatten()
    .find(Stated::valid)
}

/// The `mindiff=N` option of a miner's password: the lowest difficulty
/// the proxy hands that miner, whatever its pool asks for. `None` if
/// absent or not a positive number.
///
/// A marketplace connection (NiceHash, Braiins Hashpower) carries
/// hundreds of TH/s and refuses a pool whose difficulty starts too low
/// (NiceHash wants 500,000 at the start). A share mined at the floor
/// also meets any lower pool difficulty, so every one is still valid
/// upstream; the pool credits it at its own difficulty until its vardiff
/// (helped by `d=` and `mining.suggest_difficulty`) catches up.
pub fn min_difficulty(password: &str) -> Option<f64> {
    password
        .split(',')
        .map(str::trim)
        .find_map(|o| o.strip_prefix(MIN_DIFF_OPTION))
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0)
}

/// A difficulty as a Stratum number: whole values without a fraction.
pub fn format_difficulty(d: f64) -> String {
    if d.fract() == 0.0 && d.abs() < 1e15 {
        format!("{}", d as u64)
    } else {
        format!("{d}")
    }
}

/// The options left for the pool, `x` if none, with `d=` added from
/// the miner's floor when it gave no `d=` of its own.
fn pool_password(rest: Vec<&str>, min: Option<f64>) -> String {
    let mut rest: Vec<String> = rest.into_iter().map(str::to_string).collect();
    if let Some(d) = min.filter(|_| !rest.iter().any(|o| o.starts_with("d="))) {
        rest.retain(|o| !o.eq_ignore_ascii_case("x"));
        rest.push(format!("d={}", format_difficulty(d)));
    }
    if rest.is_empty() {
        "x".to_string()
    } else {
        rest.join(",")
    }
}

/// The password a pool should see: `password` without the proxy's own
/// `pool=`, `pw=`, `mindiff=`, `jth=` and `w=` options (`x` if nothing is left; a
/// `mindiff=N` becomes `d=N`), or `None` if it has none of them and
/// passes through unchanged.
pub fn strip_proxy_options(password: &str) -> Option<String> {
    let opts: Vec<&str> = password
        .split(',')
        .map(str::trim)
        .filter(|o| !o.is_empty())
        .collect();
    let ours = |o: &&str| {
        o.starts_with("pool=")
            || o.starts_with("pw=")
            || o.starts_with(MIN_DIFF_OPTION)
            || is_efficiency_option(o)
    };
    if !opts.iter().any(ours) {
        return None;
    }
    let rest: Vec<&str> = opts.into_iter().filter(|o| !ours(o)).collect();
    Some(pool_password(rest, min_difficulty(password)))
}

/// `params` of a `mining.authorize` with [`strip_proxy_options`] applied
/// to the password, for the default pool (which otherwise sees the
/// miner's authorize as sent).
pub fn strip_authorize_params(params: &serde_json::Value) -> serde_json::Value {
    let mut params = params.clone();
    if let Some(pw) = params.get_mut(1) {
        if let Some(clean) = pw.as_str().and_then(strip_proxy_options) {
            *pw = serde_json::Value::String(clean);
        }
    }
    params
}

/// `pool=` value → upstream, if its host is allowed.
fn allowed_upstream(pool: &str, cfg: &HomeConfig) -> Result<String, String> {
    let upstream =
        normalize_upstream(pool).ok_or_else(|| format!("pool={pool} is not host:port"))?;
    let hostport = upstream
        .strip_prefix(crate::upstream::TLS_PREFIX)
        .unwrap_or(&upstream);
    let host = hostport
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(hostport)
        .to_ascii_lowercase();
    if cfg
        .allowed_hosts
        .iter()
        .any(|h| h.eq_ignore_ascii_case(&host))
    {
        Ok(upstream)
    } else {
        Err(format!("pool host {host} is not on the allow-list"))
    }
}

/// Whether `s` looks like a mainnet Bitcoin address: bech32 / bech32m
/// (`bc1…`) or base58 P2PKH / P2SH (`1…`, `3…`). Shape only, no checksum:
/// the solo pool checks it properly and refuses the authorize otherwise.
pub fn is_mainnet_address(s: &str) -> bool {
    const BECH32: &str = "qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    const BASE58: &str = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let lower = s.to_ascii_lowercase();
    if let Some(data) = lower.strip_prefix("bc1") {
        // Mixed case is invalid bech32.
        let one_case = s == lower || s == s.to_ascii_uppercase();
        return one_case
            && (39..=59).contains(&data.len())
            && data.chars().all(|c| BECH32.contains(c));
    }
    (s.starts_with('1') || s.starts_with('3'))
        && (26..=35).contains(&s.len())
        && s.chars().all(|c| BASE58.contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: &str = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";

    #[test]
    fn recognises_mainnet_addresses() {
        assert!(is_mainnet_address(ADDR));
        assert!(is_mainnet_address(&ADDR.to_ascii_uppercase()));
        assert!(is_mainnet_address(
            "bc1p5d7rjq7g6rdk2yhzks9smlaqtedr4dekq08ge8ztwac72sfr9rusxg3297"
        ));
        assert!(is_mainnet_address("1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2"));
        assert!(is_mainnet_address("3J98t1WpEZ73CNmQviecrnyiWrnqRhWNLy"));
        assert!(!is_mainnet_address(
            "tb1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        ));
        assert!(!is_mainnet_address("asher"));
        assert!(!is_mainnet_address("bc1qshort"));
        assert!(!is_mainnet_address(
            "bc1qAr0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq"
        ));
        assert!(!is_mainnet_address("1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN0"));
    }

    #[test]
    fn address_user_gets_the_solo_pool() {
        let id =
            MinerIdentity::from_authorize(&format!("{ADDR}.bitaxe1"), "x", &HomeConfig::default());
        assert_eq!(id.supplier, ADDR);
        let home = id.home.unwrap();
        assert_eq!(home.upstream, DEFAULT_SOLO_UPSTREAM);
        assert_eq!(home.worker_name, format!("{ADDR}.bitaxe1"));
        assert_eq!(home.worker_password, "x");
    }

    #[test]
    fn pool_option_picks_an_allowed_pool_and_is_stripped() {
        let id = MinerIdentity::from_authorize(
            &format!("{ADDR}.gamma"),
            "d=1024, pool=stratum+tcp://public-pool.io:21496",
            &HomeConfig::default(),
        );
        let home = id.home.unwrap();
        assert_eq!(home.upstream, "public-pool.io:21496");
        assert_eq!(home.worker_password, "d=1024");
        assert_eq!(id.refused_pool, None);
    }

    #[test]
    fn pool_option_on_an_account_name() {
        let id = MinerIdentity::from_authorize(
            "asher.bitaxe",
            "pool=stratum.braiins.com:3333",
            &HomeConfig::default(),
        );
        assert_eq!(id.supplier, "asher");
        assert_eq!(id.home.unwrap().upstream, "stratum.braiins.com:3333");
    }

    #[test]
    fn unknown_pool_host_is_refused() {
        for pool in ["pool=phoenixd:9740", "pool=10.0.0.5:3333", "pool=nope"] {
            let id = MinerIdentity::from_authorize(ADDR, pool, &HomeConfig::default());
            assert!(id.refused_pool.is_some(), "{pool}");
            // Still falls back to the solo pool for an address user.
            assert_eq!(id.home.unwrap().upstream, DEFAULT_SOLO_UPSTREAM);
        }
        let id =
            MinerIdentity::from_authorize("asher.1", "pool=10.0.0.5:3333", &HomeConfig::default());
        assert_eq!(id.home, None);
    }

    #[test]
    fn plain_account_has_no_home_pool() {
        let id = MinerIdentity::from_authorize("asherp.rig1", "x", &HomeConfig::default());
        assert_eq!(id.supplier, "asherp");
        assert_eq!(id.home, None);
    }

    #[test]
    fn off_config_never_assigns_a_home() {
        let id =
            MinerIdentity::from_authorize(ADDR, "pool=solo.ckpool.org:3333", &HomeConfig::off());
        assert_eq!(id.home, None);
    }

    #[test]
    fn operator_worker_alone_does_not_make_a_rig_hashus() {
        let cfg = HomeConfig {
            operator_worker: Some("hashu".into()),
            ..HomeConfig::default()
        };
        // The name alone: anyone could send it.
        for u in ["hashu", "hashu.mrr1"] {
            let id = MinerIdentity::from_authorize(u, "x", &cfg);
            assert!(!id.operator, "{u}");
            assert!(id.named_like_operator, "{u}");
            assert_eq!(id.home, None, "no pool= → default pool");
            assert!(!id.borrowable(&cfg));
        }
        // With the operator secret it is Hashu's.
        let cfg = HomeConfig {
            operator_secret_sha256: Some(crate::suppliers::secret_hash("op")),
            ..cfg
        };
        let id = MinerIdentity::from_authorize("hashu.mrr1", "pw=op", &cfg);
        assert!(id.operator);
        assert!(!id.named_like_operator);
        assert!(id.borrowable(&cfg));
        // Operator rigs follow the same pool= rule as everyone else.
        let id =
            MinerIdentity::from_authorize("hashu.mrr1", "pw=op,pool=public-pool.io:21496", &cfg);
        assert!(id.operator);
        assert_eq!(id.home.unwrap().upstream, "public-pool.io:21496");
        // Prefix must end at a dot.
        let id = MinerIdentity::from_authorize("hashuevil.1", "x", &cfg);
        assert!(!id.operator);
        assert!(!id.named_like_operator);
        assert!(!id.borrowable(&cfg));
        // Home miners: kept at home, never borrowed.
        let id = MinerIdentity::from_authorize(ADDR, "x", &cfg);
        assert!(!id.borrowable(&cfg));
        // Without the setting nothing changes.
        let id = MinerIdentity::from_authorize("bob.rig1", "x", &HomeConfig::default());
        assert!(id.borrowable(&HomeConfig::default()));
    }

    #[test]
    fn operator_secret_marks_hashus_rigs_whatever_the_user() {
        let cfg = HomeConfig {
            operator_secret_sha256: Some(
                crate::suppliers::secret_hash("op-secret").to_ascii_uppercase(),
            ),
            ..HomeConfig::default()
        };
        assert!(cfg.has_operator());
        for u in [
            "acct.hashu.bitaxe1",
            "tb1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq.bitaxe1",
            ADDR,
        ] {
            let id = MinerIdentity::from_authorize(
                u,
                "pw=op-secret,pool=solo.ckpool.org:3333,d=512",
                &cfg,
            );
            assert!(id.operator, "{u}");
            assert!(!id.named_like_operator);
            assert!(id.borrowable(&cfg));
            let home = id.home.unwrap();
            assert_eq!(home.upstream, "solo.ckpool.org:3333");
            assert_eq!(home.worker_password, "d=512", "pw= never reaches a pool");
        }
        for pw in ["pw=wrong", "x", "pool=public-pool.io:21496"] {
            let id = MinerIdentity::from_authorize("acct.rig", pw, &cfg);
            assert!(!id.operator, "{pw}");
            assert!(!id.borrowable(&cfg));
        }
    }

    #[test]
    fn proxy_options_are_stripped_for_the_default_pool() {
        assert_eq!(strip_proxy_options("x"), None);
        assert_eq!(strip_proxy_options("d=512, x"), None);
        assert_eq!(strip_proxy_options("pw=s"), Some("x".into()));
        assert_eq!(
            strip_proxy_options("pw=s, d=512,pool=a:1"),
            Some("d=512".into())
        );
        assert_eq!(
            strip_authorize_params(&serde_json::json!(["u.1", "pw=s,d=9"])),
            serde_json::json!(["u.1", "d=9"])
        );
        assert_eq!(
            strip_authorize_params(&serde_json::json!(["u.1"])),
            serde_json::json!(["u.1"])
        );
    }

    #[test]
    fn mindiff_option_sets_a_floor_and_becomes_d_for_the_pool() {
        assert_eq!(min_difficulty("x,mindiff=1048576"), Some(1_048_576.0));
        assert_eq!(
            min_difficulty(" mindiff = 2 "),
            None,
            "option names are exact"
        );
        assert_eq!(min_difficulty("mindiff= 500000.5"), Some(500_000.5));
        for bad in [
            "x",
            "mindiff=",
            "mindiff=0",
            "mindiff=-5",
            "mindiff=nan",
            "mindiff=inf",
        ] {
            assert_eq!(min_difficulty(bad), None, "{bad}");
        }
        assert_eq!(
            strip_proxy_options("x,mindiff=1048576"),
            Some("d=1048576".into())
        );
        assert_eq!(strip_proxy_options("mindiff=4"), Some("d=4".into()));
        assert_eq!(
            strip_proxy_options("pw=s,d=8,mindiff=4"),
            Some("d=8".into()),
            "the miner's own d= wins"
        );
        assert_eq!(strip_proxy_options("mindiff=junk"), Some("x".into()));
        assert_eq!(format_difficulty(1.5), "1.5");
        assert_eq!(format_difficulty(1e20), "100000000000000000000");

        let cfg = HomeConfig::default();
        let id = MinerIdentity::from_authorize(
            "nh.rig",
            "pw=s,pool=public-pool.io:21496,mindiff=1048576",
            &cfg,
        );
        assert_eq!(id.home.unwrap().worker_password, "d=1048576");
    }

    #[test]
    fn pw_option_is_kept_out_of_the_pool_password() {
        let id = MinerIdentity::from_authorize(
            "alice.rig1",
            "pw=s3cret,d=512,pool=public-pool.io:21496",
            &HomeConfig::default(),
        );
        assert_eq!(id.secret.as_deref(), Some("s3cret"));
        assert_eq!(id.home.unwrap().worker_password, "d=512");
    }

    #[test]
    fn rig_naming_names_the_prefix_never_the_secret() {
        let open = HomeConfig::default().rig_naming();
        assert_eq!(open["open"], true);
        assert!(open["worker_prefix"].is_null());
        let cfg = HomeConfig {
            operator_worker: Some("acct".into()),
            operator_secret_sha256: Some("ab".repeat(32)),
            ..HomeConfig::default()
        };
        let n = cfg.rig_naming();
        assert_eq!(n["worker_prefix"], "acct");
        assert_eq!(n["secret"], true);
        assert_eq!(n["open"], false);
        assert!(!n.to_string().contains(&"ab".repeat(32)));
    }

    #[test]
    fn from_params_reads_authorize() {
        let p = serde_json::json!([ADDR, "x"]);
        let id = MinerIdentity::from_params(&p, &HomeConfig::default()).unwrap();
        assert!(id.home.is_some());
        assert!(
            MinerIdentity::from_params(&serde_json::json!([]), &HomeConfig::default()).is_none()
        );
    }

    #[test]
    fn jth_and_w_options_state_the_rigs_efficiency_and_are_stripped() {
        use crate::efficiency::Stated;
        let id = MinerIdentity::from_authorize(
            "alice.rig1",
            "pw=s,jth=17.5,d=512,pool=public-pool.io:21496",
            &HomeConfig::default(),
        );
        assert_eq!(id.efficiency, Some(Stated::JPerTh(17.5)));
        assert_eq!(id.home.unwrap().worker_password, "d=512");
        assert_eq!(strip_proxy_options("jth=21"), Some("x".into()));
        assert_eq!(strip_proxy_options("x, w=3250 ,d=8"), Some("x,d=8".into()));
        assert_eq!(rig_efficiency("x,jth= 0.1"), Some(Stated::JPerTh(0.1)));
        assert_eq!(rig_efficiency("w=3250"), Some(Stated::Watts(3250.0)));
        assert_eq!(rig_efficiency("w=3250,jth=20"), Some(Stated::JPerTh(20.0)));
        assert_eq!(rig_efficiency("jth=0,w=15"), Some(Stated::Watts(15.0)));
        for bad in [
            "x", "jth=", "jth=0", "jth=-3", "jth=1001", "jth=nan", "w=inf", "w=0", "jth=17J",
            "eff=17",
        ] {
            assert_eq!(rig_efficiency(bad), None, "{bad}");
        }
    }
}
