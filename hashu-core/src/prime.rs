//! Priming a redeemer's new Hashpool key (the mine pays the pool's entry fee).
//!
//! Hashpool (vnprc/hashpool, `hashproxyd/src/gate.rs`) pays a key it has
//! never credited nothing for its first five minutes of work: the clock
//! starts at its first valid share and starts again after a gap of more
//! than five minutes between shares. The rate a key passes at becomes its
//! proven rate, and work past four times that rate (over the last five
//! minutes) earns nothing until the higher rate has held for five
//! minutes.
//!
//! A redemption to a key that is new there would lose that work. When the
//! redeemer shows the key is new, the mine primes it instead:
//!
//! - [`Prime::judge`] runs Hashpool's own rules on every share the mine
//!   sends the key, so the redemption is credited only with the work the
//!   pool pays the key. The rest ([`Prime::unpaid_hashes`]) is the mine's
//!   cost.
//! - [`Prime::cap_hps`] keeps the redemption cheap and paid: until the gate
//!   passes, only rigs adding up to [`Prime::max_hps`] mine it; after, at
//!   most [`CAP_FACTOR`] times the proven rate, so its work stays under
//!   Hashpool's limit of four.
//!
//! The mine can't see the pool's verdicts, so it is conservative: no
//! lowest proven rate is assumed (Hashpool has one), and a share counts
//! for the redeemer only once the gate has run [`GATE_MARGIN_MS`] longer
//! than the pool's. Work the redeemer's own rigs send the same key isn't
//! seen here.

use serde::{Deserialize, Serialize};

/// Hashpool's gate (`gate_minutes`), ms.
pub const GATE_MS: u64 = 5 * 60 * 1000;

/// Hashpool's `jump_factor`: work past this many times the proven rate
/// earns nothing until the new rate is proven.
pub const JUMP_FACTOR: u128 = 4;

/// Buckets Hashpool keeps a key's last gate of credited work in.
const WINDOW_BUCKETS: u64 = 10;

/// The mine keeps a primed redemption under this many times the proven
/// rate, under Hashpool's [`JUMP_FACTOR`] so luck rarely crosses it.
pub const CAP_FACTOR: f64 = 3.0;

/// Shares count for the redeemer only once the gate has run this much
/// longer than Hashpool's, so a few seconds of clock or network delay
/// never credit work the pool didn't pay.
pub const GATE_MARGIN_MS: u64 = 10_000;

/// A gate (or jump) trial: when it started, its last share, and the work
/// of its shares after the first, as Hashpool counts it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trial {
    pub start_ms: u64,
    pub last_ms: u64,
    #[serde(with = "u128_str")]
    pub work: u128,
}

impl Trial {
    fn new(now: u64) -> Self {
        Self {
            start_ms: now,
            last_ms: now,
            work: 0,
        }
    }
}

/// The key once it passed the gate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proven {
    /// When it passed, Unix ms.
    pub at_ms: u64,
    /// Proven rate, hashes a minute.
    #[serde(with = "u128_str")]
    pub rate_hpm: u128,
    /// Credited work by bucket over the last gate, oldest first.
    #[serde(default)]
    pub window: Vec<(u64, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump: Option<Trial>,
}

/// Priming of one redemption's pool key. See the module docs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prime {
    /// The pool (stratum URL) and worker (`<key>.<name>`) being primed:
    /// only shares sent there are judged.
    pub pool_url: String,
    pub worker_name: String,
    /// Most hashrate (hashes/s) the mine primes with.
    pub max_hps: u64,
    /// Work the pool doesn't pay the key: the mine's cost.
    #[serde(with = "u128_str", default)]
    pub unpaid_hashes: u128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial: Option<Trial>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proven: Option<Proven>,
}

impl Prime {
    pub fn new(pool_url: String, worker_name: String, max_hps: u64) -> Self {
        Self {
            pool_url,
            worker_name,
            max_hps,
            unpaid_hashes: 0,
            trial: None,
            proven: None,
        }
    }

    /// Whether a share sent to `pool_url` as `worker_name` is judged here.
    pub fn covers(&self, pool_url: &str, worker_name: &str) -> bool {
        self.pool_url == pool_url && self.worker_name == worker_name
    }

    /// Whether the gate has passed (for the redeemer: with the margin).
    pub fn primed(&self, now_ms: u64) -> bool {
        self.proven
            .as_ref()
            .is_some_and(|p| now_ms >= p.at_ms.saturating_add(GATE_MARGIN_MS))
    }

    /// When the gate started (its first share), while it runs.
    pub fn gate_started_ms(&self) -> Option<u64> {
        if self.proven.is_some() {
            return None;
        }
        self.trial.as_ref().map(|t| t.start_ms)
    }

    /// Proven rate, hashes/s, once passed.
    pub fn proven_hps(&self) -> Option<f64> {
        self.proven.as_ref().map(|p| p.rate_hpm as f64 / 60.0)
    }

    /// Most hashrate (hashes/s) the redemption may take now: the priming
    /// rate until the gate passes, then [`CAP_FACTOR`] × the proven rate.
    pub fn cap_hps(&self) -> f64 {
        match self.proven_hps() {
            Some(r) => (r * CAP_FACTOR).max(self.max_hps as f64),
            None => self.max_hps as f64,
        }
    }

    /// One accepted share of `hashes` sent to the key at `now_ms`: whether
    /// the pool pays it (and so it counts for the redeemer). An unpaid
    /// share adds to [`Self::unpaid_hashes`]. Shares must come in time
    /// order; replaying the same shares gives the same answers.
    pub fn judge(&mut self, now_ms: u64, hashes: u128) -> bool {
        let paid = self.pool_pays(now_ms, hashes) && self.primed(now_ms);
        if !paid {
            self.unpaid_hashes = self.unpaid_hashes.saturating_add(hashes);
        }
        paid
    }

    /// Hashpool's verdict on the share (its `Gate::earn`).
    fn pool_pays(&mut self, now: u64, w: u128) -> bool {
        if self.proven.is_none() {
            let t = match &mut self.trial {
                Some(t) if now.saturating_sub(t.last_ms) <= GATE_MS => t,
                _ => {
                    self.trial = Some(Trial::new(now));
                    return false;
                }
            };
            t.work = t.work.saturating_add(w);
            t.last_ms = now;
            let elapsed = now.saturating_sub(t.start_ms);
            if elapsed < GATE_MS {
                return false;
            }
            let rate = per_minute(t.work, elapsed);
            self.trial = None;
            self.proven = Some(Proven {
                at_ms: now,
                rate_hpm: rate,
                window: Vec::new(),
                jump: None,
            });
        }
        let p = self.proven.as_mut().expect("set above");
        let bucket_ms = (GATE_MS / WINDOW_BUCKETS).max(1);
        let bucket = now / bucket_ms;
        let oldest = now.saturating_sub(GATE_MS) / bucket_ms;
        p.window.retain(|(b, _)| *b >= oldest);
        let credited: u128 = p.window.iter().map(|(_, s)| parse(s)).sum();
        let allowance = JUMP_FACTOR
            .saturating_mul(p.rate_hpm)
            .saturating_mul(u128::from(GATE_MS / 60_000));
        let pays = credited.saturating_add(w) <= allowance;
        if pays {
            match p.window.last_mut() {
                Some((b, s)) if *b == bucket => *s = (parse(s) + w).to_string(),
                _ => p.window.push((bucket, w.to_string())),
            }
        }
        // The jump trial runs from the first share past the allowance
        // while the key keeps submitting; after a gate of it, what it
        // measured is the proven rate.
        match &mut p.jump {
            None if !pays => p.jump = Some(Trial::new(now)),
            None => {}
            Some(t) if now.saturating_sub(t.last_ms) > GATE_MS => {
                p.jump = (!pays).then(|| Trial::new(now));
            }
            Some(t) => {
                t.work = t.work.saturating_add(w);
                t.last_ms = now;
                let elapsed = now.saturating_sub(t.start_ms);
                if elapsed >= GATE_MS {
                    p.rate_hpm = p.rate_hpm.max(per_minute(t.work, elapsed));
                    p.jump = None;
                }
            }
        }
        pays
    }
}

fn per_minute(work: u128, elapsed_ms: u64) -> u128 {
    if elapsed_ms == 0 {
        return 0;
    }
    work.saturating_mul(60_000) / u128::from(elapsed_ms)
}

fn parse(s: &str) -> u128 {
    s.parse().unwrap_or(0)
}

/// u128 as a decimal string: it doesn't fit a JSON number portably.
mod u128_str {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &u128, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&v.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u128, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TH: u128 = 1_000_000_000_000;
    const MIN: u64 = 60_000;

    fn prime() -> Prime {
        Prime::new(
            "stratum+tcp://pool:1".into(),
            "02ab.w".into(),
            8 * TH as u64,
        )
    }

    /// Shares of `per` hashes every `every` ms from `from` to `to`: how
    /// many the pool paid the redeemer.
    fn run(p: &mut Prime, from: u64, to: u64, every: u64, per: u128) -> (u32, u32) {
        let (mut paid, mut unpaid) = (0, 0);
        let mut t = from;
        while t <= to {
            if p.judge(t, per) {
                paid += 1;
            } else {
                unpaid += 1;
            }
            t += every;
        }
        (paid, unpaid)
    }

    #[test]
    fn the_first_five_minutes_and_the_margin_are_the_mines() {
        let mut p = prime();
        // 1 TH/s, one share a minute: 60 TH each.
        let (paid, unpaid) = run(&mut p, 0, 4 * MIN, MIN, 60 * TH);
        assert_eq!((paid, unpaid), (0, 5));
        assert_eq!(p.gate_started_ms(), Some(0));
        assert!(p.proven.is_none());
        // The share at 5:00 passes the pool's gate but is within the margin.
        assert!(!p.judge(5 * MIN, 60 * TH));
        assert_eq!(p.proven_hps(), Some(1e12));
        assert!(p.gate_started_ms().is_none());
        assert!(!p.primed(5 * MIN));
        assert!(p.primed(5 * MIN + GATE_MARGIN_MS));
        assert!(p.judge(6 * MIN, 60 * TH));
        assert_eq!(p.unpaid_hashes, 6 * 60 * TH);
    }

    #[test]
    fn a_gap_longer_than_the_gate_starts_it_again() {
        let mut p = prime();
        run(&mut p, 0, 3 * MIN, MIN, 60 * TH);
        assert!(!p.judge(9 * MIN, 60 * TH));
        assert_eq!(p.gate_started_ms(), Some(9 * MIN));
    }

    #[test]
    fn work_past_four_times_the_proven_rate_is_unpaid_until_proven() {
        let mut p = prime();
        run(&mut p, 0, 5 * MIN, MIN, 60 * TH);
        let proven = p.proven.as_ref().unwrap().rate_hpm;
        assert_eq!(proven, 60 * TH);
        // Three times the rate: all paid, rate unchanged.
        let (paid, unpaid) = run(&mut p, 6 * MIN, 16 * MIN, MIN, 180 * TH);
        assert_eq!((paid, unpaid), (11, 0));
        assert_eq!(p.proven.as_ref().unwrap().rate_hpm, proven);
        // Ten times: some unpaid, then the new rate is proven and all paid.
        let (_, unpaid) = run(&mut p, 17 * MIN, 30 * MIN, MIN, 600 * TH);
        assert!(unpaid > 0);
        assert!(p.proven.as_ref().unwrap().rate_hpm >= 500 * TH);
        let (paid, unpaid) = run(&mut p, 31 * MIN, 40 * MIN, MIN, 600 * TH);
        assert_eq!((paid, unpaid), (10, 0));
    }

    #[test]
    fn a_long_gap_drops_a_jump_trial() {
        let mut p = prime();
        run(&mut p, 0, 5 * MIN, MIN, 60 * TH);
        // Past the allowance at once: a jump trial starts.
        assert!(!p.judge(6 * MIN, 2_000 * TH));
        assert!(p.proven.as_ref().unwrap().jump.is_some());
        // A gap, then a paid share: the trial ends without a new rate.
        assert!(p.judge(20 * MIN, 60 * TH));
        assert!(p.proven.as_ref().unwrap().jump.is_none());
        assert_eq!(p.proven.as_ref().unwrap().rate_hpm, 60 * TH);
        // A gap, then another share past it: a new trial.
        assert!(!p.judge(40 * MIN, 2_000 * TH));
        assert!(!p.judge(50 * MIN, 2_000 * TH));
        assert!(p.proven.as_ref().unwrap().jump.is_some());
    }

    #[test]
    fn the_cap_is_the_priming_rate_then_three_times_the_proven_rate() {
        let mut p = prime();
        assert_eq!(p.cap_hps(), 8e12);
        run(&mut p, 0, 5 * MIN, MIN, 600 * TH);
        // Proven 10 TH/s: cap 30 TH/s.
        assert_eq!(p.cap_hps().round(), 30e12);
        // Never below the priming rate.
        let mut slow = prime();
        run(&mut slow, 0, 5 * MIN, MIN, 6 * TH);
        assert_eq!(slow.cap_hps(), 8e12);
    }

    #[test]
    fn it_covers_its_own_pool_and_worker_only() {
        let p = prime();
        assert!(p.covers("stratum+tcp://pool:1", "02ab.w"));
        assert!(!p.covers("stratum+tcp://pool:1", "02ab.x"));
        assert!(!p.covers("stratum+tcp://other:1", "02ab.w"));
    }

    #[test]
    fn it_round_trips_through_json_and_replays_alike() {
        let mut p = prime();
        run(&mut p, 0, 7 * MIN, MIN, 600 * TH);
        p.judge(8 * MIN, 9_000 * TH);
        let back: Prime = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
        let mut q = prime();
        run(&mut q, 0, 7 * MIN, MIN, 600 * TH);
        q.judge(8 * MIN, 9_000 * TH);
        assert_eq!(q, p);
        assert_eq!(per_minute(5, 0), 0);
        assert_eq!(parse("x"), 0);
        assert!(serde_json::from_str::<Prime>(
            r#"{"pool_url":"a","worker_name":"b","max_hps":1,"unpaid_hashes":"x"}"#
        )
        .is_err());
    }
}
