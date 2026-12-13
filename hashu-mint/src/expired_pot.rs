//! Ehash earned for expired epochs, earmarked per epoch keyset (#228).
//!
//! When an epoch ends and a designated pool is set, the mine mines the
//! epoch's unspent TiH into that pool on the holders' behalf. What the
//! pool pays for that work (Hashpool ehash) goes into the epoch's pot and
//! stays there, unconverted, until holders of the epoch's expired vouchers
//! claim it.
//!
//! - **Owed.** The epoch's unspent TiH when it ended, counted as the mine's
//!   signatures minus spent proofs on its keyset, plus redemption change
//!   that comes back on it later ([`Pots::add_owed`]).
//! - **Pro rata.** A holder who spends `x` TiH of the epoch's vouchers gets
//!   `x / (owed − claimed)` of what the pot holds then, per pool unit
//!   ([`pro_rata`]), rounded down; whoever claims last takes the rest, so
//!   rounding never strands ehash and never overpays.
//! - **Short.** A pot the pool never paid in full (top-ups ran out) pays
//!   claims full value instead, `x` TiH's worth of ehash at the pool's
//!   share scale, until its ehash runs out ([`Pot::rolling`]).
//! - **Rolled forward.** When a pot has no ehash to pay from (a short
//!   pot's ehash used up; a pot the operator released as a last resort is
//!   settled short, with whatever ehash it earned), its vouchers convert
//!   1:1 into the current
//!   epoch instead ([`Pot::rolls_forward`], counted in
//!   [`Pot::rolled_tih`]). Otherwise holders wait for its ehash: a failed
//!   pool is the operator's to replace, not a reason to reopen 1:1.
//! - **Settled.** Claims open once the epoch's work is fully mined and
//!   collected, and what the pool paid covers what is owed
//!   ([`coverage`]): work the pool didn't pay for (a new key's entry fee,
//!   rejected shares) is mined again in top-up tranches first.
//!
//! The file is the only record of the proofs: it is written whole to a
//! temporary file and renamed into place on every change.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use cdk::nuts::Proofs;
use serde::{Deserialize, Serialize};

use crate::hashpool::{total, SplitPlan};

/// One expired epoch's pot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pot {
    pub epoch: u64,
    /// TiH of the epoch's vouchers left unspent: what is mined into the pool.
    pub owed_tih: u64,
    /// TiH of the epoch's vouchers already claimed against the pot.
    #[serde(default)]
    pub claimed_tih: u64,
    /// The work is mined and collected: claims are open.
    #[serde(default)]
    pub settled: bool,
    /// Ehash held for the epoch, by pool unit.
    #[serde(default)]
    pub units: BTreeMap<String, Proofs>,
    /// The mine's own redemptions mining the epoch's TiH into the pool
    /// (ids, oldest first): one, plus one more each time change came back.
    #[serde(default)]
    pub tranches: Vec<String>,
    /// TiH those redemptions were opened for.
    #[serde(default)]
    pub opened_tih: u64,
    /// When the last of them finished (Unix ms); unset while one runs.
    #[serde(default)]
    pub mined_ms: Option<u64>,
    /// Claims against the pot, by claim id.
    #[serde(default)]
    pub claims: BTreeMap<String, Claim>,
    /// The pool mint each unit's ehash is held at, by unit. A unit not
    /// listed is at the designated pool's (main) mint.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unit_mints: BTreeMap<String, String>,
    /// Every ehash the pool paid for the epoch, by unit, including what
    /// claims have taken out since: what the pool credited the work with.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub earned: BTreeMap<String, u64>,
    /// TiH mined on top of what is owed because the pool paid less than
    /// the owed work ([`coverage`]).
    #[serde(default)]
    pub topup_tih: u64,
    /// Settled after checking that the pool's pay covers what is owed (or
    /// that it can't be checked, or top-ups are spent). A pot settled
    /// before that check existed is reopened once to be checked.
    #[serde(default)]
    pub covered: bool,
    /// Settled short: the pool paid for less than is owed and top-ups ran
    /// out. Claims are paid full value while the ehash lasts.
    #[serde(default)]
    pub short: bool,
    /// TiH per ehash of each unit, at the pool's share scale when the pot
    /// settled short.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tih_per: BTreeMap<String, u64>,
    /// TiH of the epoch's vouchers converted 1:1 into a later epoch once
    /// the ehash of a short pot ran out.
    #[serde(default)]
    pub rolled_tih: u64,
    /// The operator released the epoch (last resort, e.g. no ehash pool
    /// works): mining stops and it is settled short, so holders claim the
    /// ehash already earned at full value ([`Self::tih_per`]) and what that
    /// doesn't cover converts 1:1 on demand; the mine owes it again.
    #[serde(default)]
    pub released: bool,
    /// TiH of the epoch's owed work covered by ehash moved in from the
    /// ehash reserve when it was sealed (#257): that much less is mined.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub seeded_tih: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The ehash reserve (#257): ehash the mine mined (or took in swaps) at its
/// reserve pools to back what it owes now, kept for holders. It only
/// seeds the pots of epochs as they end ([`Pots::seed`]); the operator
/// never converts it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reserve {
    /// Ehash held, by pool unit.
    #[serde(default)]
    pub units: BTreeMap<String, Proofs>,
    /// The pool mint each unit is held at.
    #[serde(default)]
    pub unit_mints: BTreeMap<String, String>,
    /// Every ehash that came in, by unit (what seeding took out included).
    #[serde(default)]
    pub earned: BTreeMap<String, u64>,
    /// The mine's own redemptions mining into the reserve, oldest first.
    #[serde(default)]
    pub tranches: Vec<String>,
    /// TiH those redemptions were opened for.
    #[serde(default)]
    pub opened_tih: u64,
    /// TiH of work moved into each epoch's pot when it was sealed.
    #[serde(default)]
    pub seeded: BTreeMap<u64, u64>,
}

impl Reserve {
    /// Ehash held, by unit.
    pub fn held(&self) -> BTreeMap<String, u64> {
        self.units
            .iter()
            .map(|(u, p)| (u.clone(), total(p)))
            .filter(|(_, n)| *n > 0)
            .collect()
    }
}

/// What to do with a pot whose work is mined and collected, given what the
/// pool paid for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// The pay covers what is owed, to within one ehash: settle.
    Covered,
    /// The pay can't be counted as work (no ehash, or a unit the pool
    /// gives no share scale for): settle on the work sent, as before.
    Unknown,
    /// Short by this many TiH: mine them too before settling.
    TopUp(u64),
    /// Short by this many TiH, but top-ups already reached
    /// [`MAX_TOPUP_SHARE`] of what is owed: settle short.
    GiveUp(u64),
}

/// Top-ups stop once they reach this share of the epoch's owed TiH, so a
/// pool that underpays every share can't keep the mine mining for it.
pub const MAX_TOPUP_SHARE: f64 = 0.5;

/// What to do with a pot owing `owed_tih`, topped up by `topup_tih` so
/// far, whose pay counts as `earned` = (TiH it stands for, TiH in its
/// largest ehash) when the pool publishes its scale.
pub fn coverage(owed_tih: u64, topup_tih: u64, earned: Option<(u64, u64)>) -> Coverage {
    let Some((earned_tih, per_ehash)) = earned else {
        return Coverage::Unknown;
    };
    let short = owed_tih.saturating_sub(earned_tih);
    if short == 0 || short < per_ehash {
        return Coverage::Covered;
    }
    if (topup_tih + short) as f64 > owed_tih as f64 * MAX_TOPUP_SHARE {
        return Coverage::GiveUp(short);
    }
    Coverage::TopUp(short)
}

/// One holder's claim: `amount_tih` of the epoch's vouchers spent for
/// `share` of the pot. The ehash is split off at the pool when the holder
/// fetches it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub amount_tih: u64,
    /// Ehash owed, by unit.
    pub share: BTreeMap<String, u64>,
    /// Tokens handed over, by unit.
    #[serde(default)]
    pub tokens: BTreeMap<String, String>,
    /// A split under way at the pool: the unit and the plan. The plan's
    /// inputs are out of the pot until it finishes.
    #[serde(default)]
    pub inflight: Option<(String, SplitPlan)>,
}

impl Claim {
    /// Units still owed and not under way.
    fn owed(&self) -> impl Iterator<Item = (&String, &u64)> {
        self.share.iter().filter(move |(u, _)| {
            !self.tokens.contains_key(*u) && self.inflight.as_ref().is_none_or(|(i, _)| i != *u)
        })
    }

    /// Every unit handed over.
    pub fn done(&self) -> bool {
        self.share.keys().all(|u| self.tokens.contains_key(u))
    }
}

impl Pot {
    /// Ehash held, by unit.
    pub fn held(&self) -> BTreeMap<String, u64> {
        self.units
            .iter()
            .map(|(u, p)| (u.clone(), total(p)))
            .filter(|(_, n)| *n > 0)
            .collect()
    }

    /// Ehash held and not owed to a claim yet, by unit.
    pub fn available(&self) -> BTreeMap<String, u64> {
        let mut m = self.held();
        for c in self.claims.values() {
            for (u, n) in c.owed() {
                if let Some(h) = m.get_mut(u) {
                    *h = h.saturating_sub(*n);
                }
            }
        }
        m.retain(|_, n| *n > 0);
        m
    }

    /// What the pool paid, counted from what the pot holds and what
    /// claims took out: for pots filed before [`Pot::earned`] was kept.
    fn count_earned(&self) -> BTreeMap<String, u64> {
        let mut m: BTreeMap<String, u64> = self
            .units
            .iter()
            .map(|(u, p)| (u.clone(), total(p)))
            .collect();
        for c in self.claims.values() {
            for (u, n) in &c.share {
                if c.tokens.contains_key(u) {
                    *m.entry(u.clone()).or_default() += n;
                }
            }
            if let Some((u, plan)) = &c.inflight {
                *m.entry(u.clone()).or_default() += total(&plan.inputs);
            }
        }
        m.retain(|_, n| *n > 0);
        m
    }

    /// TiH still to be claimed (or rolled forward).
    pub fn unclaimed_tih(&self) -> u64 {
        self.owed_tih
            .saturating_sub(self.claimed_tih)
            .saturating_sub(self.rolled_tih)
    }

    /// Claims are paid full value (the pot settled short).
    pub fn full_value(&self) -> bool {
        self.short && !self.tih_per.is_empty()
    }

    /// TiH a claim can take now: the work the available ehash stands for in
    /// a short pot, what is unclaimed otherwise.
    pub fn claimable_tih(&self) -> u64 {
        if !self.full_value() {
            return self.unclaimed_tih();
        }
        let worth: u64 = self
            .available()
            .iter()
            .filter_map(|(u, n)| self.tih_per.get(u).map(|r| r.saturating_mul(*n)))
            .sum();
        worth.min(self.unclaimed_tih())
    }

    /// A short pot whose ehash has run out (less than one ehash's worth
    /// left): its remaining vouchers convert 1:1 into the current epoch.
    pub fn rolling(&self) -> bool {
        if !(self.settled && self.full_value()) {
            return false;
        }
        let least = self.tih_per.values().copied().min().unwrap_or(1).max(1);
        self.claimable_tih() < least
    }

    /// No ehash to pay the epoch's vouchers from: a short pot whose ehash
    /// ran out (released ones included), or one the operator released with
    /// no ehash it can value. Its vouchers convert 1:1 into the current
    /// epoch instead. Any other pot waits for its ehash.
    pub fn rolls_forward(&self) -> bool {
        self.rolling() || (self.released && !self.full_value())
    }

    /// What a claim of `amount_tih` would get now, by unit.
    pub fn share_of(&self, amount_tih: u64) -> BTreeMap<String, u64> {
        if self.full_value() {
            // Full value, oldest unit first.
            let mut left = amount_tih;
            let mut out = BTreeMap::new();
            for (u, held) in self.available() {
                let Some(&rate) = self.tih_per.get(&u) else {
                    continue;
                };
                let n = (left / rate.max(1)).min(held);
                if n > 0 {
                    out.insert(u, n);
                    left -= n * rate.max(1);
                }
            }
            return out;
        }
        let left = self.unclaimed_tih();
        self.available()
            .into_iter()
            .map(|(u, held)| (u, pro_rata(held, amount_tih, left)))
            .filter(|(_, n)| *n > 0)
            .collect()
    }
}

/// Why a claim of `amount_tih` on `pot` is refused, if it is.
pub fn check_claim(pot: &Pot, amount_tih: u64) -> Result<(), String> {
    if !pot.settled {
        return Err(format!(
            "epoch {}'s hashes are still being mined into the pool; claim once that is done",
            pot.epoch
        ));
    }
    if pot.released && !pot.full_value() {
        return Err(format!(
            "epoch {} was released with no ehash to claim: convert its vouchers 1:1 into the current epoch",
            pot.epoch
        ));
    }
    if pot.rolling() {
        return Err(format!(
            "epoch {}'s ehash is used up: convert its vouchers 1:1 into the current epoch instead",
            pot.epoch
        ));
    }
    if amount_tih == 0 || amount_tih > pot.claimable_tih() {
        return Err(format!(
            "epoch {} has {} TiH left to claim",
            pot.epoch,
            pot.claimable_tih()
        ));
    }
    if pot.share_of(amount_tih).is_empty() {
        return Err("that share of the pool's pay rounds to nothing".into());
    }
    Ok(())
}

/// `held × x / left`, rounded down; all of `held` when `x` covers `left`.
pub fn pro_rata(held: u64, x: u64, left: u64) -> u64 {
    if left == 0 || x >= left {
        return held;
    }
    ((held as u128 * x as u128) / left as u128) as u64
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Persisted {
    /// Pots by the expired epoch's keyset id.
    #[serde(default)]
    pots: BTreeMap<String, Pot>,
    /// First epoch whose expiry is mined into the pool: the current one when
    /// the pool was first configured. Epochs that ended before keep the
    /// 1:1 conversion they were sold with.
    #[serde(default)]
    since_epoch: Option<u64>,
    /// Highest hashrate (hashes/s) the mine has kept up for the pool's gate
    /// span on its key: what the pool counts as the key's proven rate.
    #[serde(default)]
    proven_hps: f64,
    /// The proven rate per pool mint (each mint is its own key there).
    /// A mint not listed falls back to `proven_hps`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    proven_at: BTreeMap<String, f64>,
    /// Every pool mint the mine has mined expired epochs into: where its
    /// keys may still have pay to collect.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    mined_mints: std::collections::BTreeSet<String>,
    /// The one pot being mined (keyset id). Pots take turns so every
    /// ehash the pool pays while one mines is that epoch's alone.
    #[serde(default)]
    active: Option<String>,
    /// Since when (Unix ms) mining sealed epochs into the pool has made no
    /// progress, and why: for the operator's alert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stalled: Option<(u64, String)>,
    /// TiH per ehash of each pool unit, as last read from its pool's mint:
    /// what a released pot's ehash is worth while that mint is down.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    rates: BTreeMap<String, u64>,
    /// The ehash reserve (#257).
    #[serde(default)]
    reserve: Reserve,
}

/// Every expired epoch's pot, kept in `expired-ehash.json`.
#[derive(Debug)]
pub struct Pots {
    path: Option<PathBuf>,
    inner: Mutex<Persisted>,
}

impl Pots {
    /// Open the store at `path` (`None`: memory only, for tests).
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let mut inner: Persisted = match &path {
            Some(p) if p.exists() => serde_json::from_slice(&std::fs::read(p)?)?,
            _ => Persisted::default(),
        };
        for pot in inner.pots.values_mut() {
            if pot.earned.is_empty() {
                pot.earned = pot.count_earned();
            }
        }
        Ok(Self {
            path,
            inner: Mutex::new(inner),
        })
    }

    fn save(&self, p: &Persisted) {
        let Some(path) = &self.path else { return };
        let tmp = path.with_extension("json.tmp");
        let r = serde_json::to_vec_pretty(p)
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(&tmp, b))
            .and_then(|_| std::fs::rename(&tmp, path));
        if let Err(e) = r {
            tracing::error!(path = %path.display(), error = %e, "could not save expired-epoch ehash");
        }
    }

    pub fn get(&self, keyset_id: &str) -> Option<Pot> {
        self.inner.lock().unwrap().pots.get(keyset_id).cloned()
    }

    pub fn all(&self) -> BTreeMap<String, Pot> {
        self.inner.lock().unwrap().pots.clone()
    }

    /// Open epoch `epoch`'s pot for keyset `keyset_id` owing `owed_tih`.
    /// Opening it again changes nothing: the first count stands.
    pub fn open_epoch(&self, keyset_id: &str, epoch: u64, owed_tih: u64) -> Pot {
        let mut g = self.inner.lock().unwrap();
        let pot = g
            .pots
            .entry(keyset_id.to_string())
            .or_insert_with(|| Pot {
                epoch,
                owed_tih,
                ..Default::default()
            })
            .clone();
        self.save(&g);
        pot
    }

    /// Set the TiH owed for `keyset_id` (it only grows: redemption change
    /// that came back on the keyset after it expired). More to mine
    /// reopens a settled pot.
    pub fn set_owed(&self, keyset_id: &str, owed_tih: u64) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        let pot = g.pots.get_mut(keyset_id).ok_or("no pot for that keyset")?;
        if owed_tih > pot.owed_tih {
            pot.owed_tih = owed_tih;
            // A released epoch isn't mined any more: late change converts.
            if !pot.released {
                pot.settled = false;
            }
            self.save(&g);
        }
        Ok(())
    }

    /// Record redemption `id` mining `tih` more of `keyset_id`'s TiH.
    pub fn add_tranche(&self, keyset_id: &str, id: &str, tih: u64) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        let pot = g.pots.get_mut(keyset_id).ok_or("no pot for that keyset")?;
        if !pot.tranches.iter().any(|t| t == id) {
            pot.tranches.push(id.to_string());
            pot.opened_tih += tih;
            pot.mined_ms = None;
            self.save(&g);
        }
        Ok(())
    }

    /// Record when `keyset_id`'s redemptions all finished (`None`: one runs).
    pub fn set_mined(&self, keyset_id: &str, at_ms: Option<u64>) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        let pot = g.pots.get_mut(keyset_id).ok_or("no pot for that keyset")?;
        if pot.mined_ms != at_ms {
            pot.mined_ms = at_ms;
            self.save(&g);
        }
        Ok(())
    }

    /// The first epoch mined into the pool, set to `current` the first time.
    pub fn since_epoch(&self, current: u64) -> u64 {
        let mut g = self.inner.lock().unwrap();
        if let Some(e) = g.since_epoch {
            return e;
        }
        g.since_epoch = Some(current);
        self.save(&g);
        current
    }

    /// The first epoch mined into the pool, if one is set yet.
    pub fn since(&self) -> Option<u64> {
        self.inner.lock().unwrap().since_epoch
    }

    /// Forget the first epoch mined into the pool: the operator turned the
    /// pool back on, so the next pass sets it to the epoch running then.
    /// Epochs that ended while it was off keep their 1:1 conversion.
    pub fn restart_since(&self) {
        let mut g = self.inner.lock().unwrap();
        if g.since_epoch.take().is_some() {
            self.save(&g);
        }
    }

    /// The proven rate at pool mint `mint`.
    pub fn proven_hps_at(&self, mint: &str) -> f64 {
        let g = self.inner.lock().unwrap();
        g.proven_at.get(mint).copied().unwrap_or(g.proven_hps)
    }

    /// Raise the proven rate at pool mint `mint` to `hps` if higher.
    pub fn raise_proven_at(&self, mint: &str, hps: f64) {
        let mut g = self.inner.lock().unwrap();
        let cur = g.proven_at.get(mint).copied().unwrap_or(g.proven_hps);
        if hps.is_finite() && hps > cur {
            g.proven_at.insert(mint.to_string(), hps);
            self.save(&g);
        }
    }

    /// Remember that the mine mined into pool mint `mint`.
    pub fn add_mined_mint(&self, mint: &str) {
        let mut g = self.inner.lock().unwrap();
        if g.mined_mints.insert(mint.to_string()) {
            self.save(&g);
        }
    }

    /// Every pool mint the mine has mined expired epochs into.
    pub fn mined_mints(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap()
            .mined_mints
            .iter()
            .cloned()
            .collect()
    }

    pub fn proven_hps(&self) -> f64 {
        self.inner.lock().unwrap().proven_hps
    }

    /// Raise the proven rate to `hps` if higher.
    pub fn raise_proven(&self, hps: f64) {
        let mut g = self.inner.lock().unwrap();
        if hps.is_finite() && hps > g.proven_hps {
            g.proven_hps = hps;
            self.save(&g);
        }
    }

    /// TiH of sealed epochs still in holders' hands: owed as the pool
    /// work, not as vouchers.
    pub fn unclaimed_tih(&self) -> u64 {
        self.inner
            .lock()
            .unwrap()
            .pots
            .values()
            .map(Pot::unclaimed_tih)
            .sum()
    }

    /// File ehash earned for `keyset_id`'s epoch.
    pub fn deposit(&self, keyset_id: &str, unit: &str, proofs: Proofs) -> Result<(), String> {
        self.deposit_from(keyset_id, None, unit, proofs)
    }

    /// As [`Self::deposit`], for ehash held at pool mint `mint` (`None`:
    /// the designated pool's main mint).
    pub fn deposit_from(
        &self,
        keyset_id: &str,
        mint: Option<&str>,
        unit: &str,
        proofs: Proofs,
    ) -> Result<(), String> {
        if proofs.is_empty() {
            return Ok(());
        }
        let mut g = self.inner.lock().unwrap();
        let pot = g.pots.get_mut(keyset_id).ok_or("no pot for that keyset")?;
        if let Some(m) = mint {
            pot.unit_mints.insert(unit.to_string(), m.to_string());
        }
        *pot.earned.entry(unit.to_string()).or_default() += total(&proofs);
        pot.units
            .entry(unit.to_string())
            .or_default()
            .extend(proofs);
        self.save(&g);
        Ok(())
    }

    /// Record claim `id`: `amount_tih` of `keyset_id`'s vouchers spent for
    /// their share of the pot. The same id again answers the same claim.
    /// Refused before the pot settles, past what is unclaimed, or when the
    /// share would be nothing.
    pub fn claim(&self, keyset_id: &str, id: &str, amount_tih: u64) -> Result<Claim, String> {
        let mut g = self.inner.lock().unwrap();
        let pot = g.pots.get_mut(keyset_id).ok_or("that keyset has no pot")?;
        if let Some(c) = pot.claims.get(id) {
            return Ok(c.clone());
        }
        check_claim(pot, amount_tih)?;
        let c = Claim {
            amount_tih,
            share: pot.share_of(amount_tih),
            ..Default::default()
        };
        pot.claimed_tih += amount_tih;
        pot.claims.insert(id.to_string(), c.clone());
        self.save(&g);
        Ok(c)
    }

    /// The pot of the claim `id`, and its keyset.
    pub fn find_claim(&self, id: &str) -> Option<(String, Pot)> {
        let g = self.inner.lock().unwrap();
        g.pots
            .iter()
            .find(|(_, p)| p.claims.contains_key(id))
            .map(|(k, p)| (k.clone(), p.clone()))
    }

    /// Start handing claim `id` its `unit`: when `inputs` (all of the
    /// unit the pot holds, as read before planning) are still all of it,
    /// take them out and keep `plan`. False when the pot changed.
    pub fn begin_split(
        &self,
        keyset_id: &str,
        id: &str,
        unit: &str,
        plan: SplitPlan,
    ) -> Result<bool, String> {
        let mut g = self.inner.lock().unwrap();
        let pot = g.pots.get_mut(keyset_id).ok_or("that keyset has no pot")?;
        let c = pot.claims.get(id).ok_or("unknown claim")?;
        if c.inflight.is_some() {
            return Err("another split of this claim is under way".into());
        }
        if pot.units.get(unit) != Some(&plan.inputs) {
            return Ok(false);
        }
        pot.units.remove(unit);
        pot.claims.get_mut(id).expect("checked").inflight = Some((unit.to_string(), plan));
        self.save(&g);
        Ok(true)
    }

    /// Finish handing claim `id` its `unit`: record `token`, put `rest`
    /// back in the pot, clear the split.
    pub fn finish_unit(
        &self,
        keyset_id: &str,
        id: &str,
        unit: &str,
        token: String,
        rest: Proofs,
    ) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        let pot = g.pots.get_mut(keyset_id).ok_or("that keyset has no pot")?;
        let c = pot.claims.get_mut(id).ok_or("unknown claim")?;
        if c.inflight.as_ref().is_some_and(|(u, _)| u == unit) {
            c.inflight = None;
        }
        c.tokens.insert(unit.to_string(), token);
        if !rest.is_empty() {
            pot.units.entry(unit.to_string()).or_default().extend(rest);
        }
        self.save(&g);
        Ok(())
    }

    /// Record top-up redemption `id` mining `tih` more of `keyset_id`'s
    /// work because the pool paid less than what is owed.
    pub fn add_topup(&self, keyset_id: &str, id: &str, tih: u64) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        let pot = g.pots.get_mut(keyset_id).ok_or("no pot for that keyset")?;
        if !pot.tranches.iter().any(|t| t == id) {
            pot.tranches.push(id.to_string());
            pot.topup_tih += tih;
            pot.mined_ms = None;
            self.save(&g);
        }
        Ok(())
    }

    /// Reopen every pot settled without checking that the pool's pay
    /// covers it, so it is checked (and topped up) in its turn. Answers
    /// their epochs.
    pub fn reopen_unchecked(&self) -> Vec<u64> {
        let mut g = self.inner.lock().unwrap();
        let mut epochs = Vec::new();
        for pot in g.pots.values_mut() {
            if pot.settled && !pot.covered {
                pot.settled = false;
                epochs.push(pot.epoch);
            }
        }
        if !epochs.is_empty() {
            self.save(&g);
        }
        epochs
    }

    /// Settle `keyset_id` short: the pool's pay, at `tih_per` TiH per ehash
    /// of each unit, doesn't cover what is owed. Claims are paid full value
    /// until the ehash runs out; then its vouchers roll forward.
    pub fn settle_short(
        &self,
        keyset_id: &str,
        tih_per: BTreeMap<String, u64>,
    ) -> Result<(), String> {
        {
            let mut g = self.inner.lock().unwrap();
            let pot = g.pots.get_mut(keyset_id).ok_or("no pot for that keyset")?;
            pot.short = !tih_per.is_empty();
            pot.tih_per = tih_per;
        }
        self.settle(keyset_id)
    }

    /// Count what of `keyset_id`'s vouchers was converted forward (while
    /// it had no ehash to claim, or as change of the claim that took the
    /// last of a short pot's): its unclaimed TiH beyond the `unspent_tih`
    /// still in holders' hands. Only claims and those conversions spend a
    /// sealed epoch's vouchers, and claims count as claimed.
    /// Answers the TiH rolled in all.
    pub fn count_rolled(&self, keyset_id: &str, unspent_tih: u64) -> Result<u64, String> {
        let mut g = self.inner.lock().unwrap();
        let pot = g.pots.get_mut(keyset_id).ok_or("no pot for that keyset")?;
        let gone = pot.unclaimed_tih().saturating_sub(unspent_tih);
        if gone > 0 {
            pot.rolled_tih += gone;
            self.save(&g);
        }
        Ok(g.pots[keyset_id].rolled_tih)
    }

    /// Whether every sealed keyset among `ids` rolls forward now (and at
    /// least one is sealed): see [`Pot::rolls_forward`].
    pub fn all_rolling<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> bool {
        let g = self.inner.lock().unwrap();
        let mut any = false;
        for id in ids {
            if let Some(p) = g.pots.get(id) {
                if !p.rolls_forward() {
                    return false;
                }
                any = true;
            }
        }
        any
    }

    /// Mark the epoch's work mined and collected, and its pay checked:
    /// claims open.
    pub fn settle(&self, keyset_id: &str) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        let pot = g.pots.get_mut(keyset_id).ok_or("no pot for that keyset")?;
        pot.settled = true;
        pot.covered = true;
        if g.active.as_deref() == Some(keyset_id) {
            g.active = None;
        }
        self.save(&g);
        Ok(())
    }

    /// Record the pass at `now`: progress (`None`), or why it made none.
    /// The stall clock starts at the first pass without progress.
    pub fn note_progress(&self, stalled: Option<&str>, now: u64) {
        let mut g = self.inner.lock().unwrap();
        let next = stalled.map(|why| {
            let since = g.stalled.as_ref().map_or(now, |(t, _)| *t);
            (since, why.to_string())
        });
        if g.stalled != next {
            g.stalled = next;
            self.save(&g);
        }
    }

    /// Since when and why mining into the pool has made no progress, once
    /// that has lasted `after_ms` up to `now`.
    pub fn stalled(&self, now: u64, after_ms: u64) -> Option<(u64, String)> {
        self.inner
            .lock()
            .unwrap()
            .stalled
            .clone()
            .filter(|(t, _)| now.saturating_sub(*t) >= after_ms)
    }

    /// Remember each unit's TiH per ehash, as just read from its pool.
    pub fn note_rates(&self, rates: &BTreeMap<String, u64>) {
        let mut g = self.inner.lock().unwrap();
        let before = g.rates.clone();
        g.rates.extend(rates.iter().map(|(u, r)| (u.clone(), *r)));
        if g.rates != before {
            self.save(&g);
        }
    }

    /// Each unit's TiH per ehash as last read ([`Self::note_rates`]).
    pub fn known_rates(&self) -> BTreeMap<String, u64> {
        self.inner.lock().unwrap().rates.clone()
    }

    /// Release epoch `epoch` (the operator's last resort): mining it stops
    /// and it settles short, so holders claim the ehash it holds at full
    /// value, `tih_per` TiH per ehash of each unit (a unit with no rate
    /// can't be valued and stays with the mine), and what that doesn't
    /// cover converts 1:1 on demand. Answers its keyset; refused for an
    /// epoch already settled.
    pub fn release(&self, epoch: u64, tih_per: &BTreeMap<String, u64>) -> Result<String, String> {
        let mut g = self.inner.lock().unwrap();
        let (id, pot) = g
            .pots
            .iter_mut()
            .find(|(_, p)| p.epoch == epoch)
            .ok_or_else(|| format!("epoch {epoch} isn't sealed"))?;
        if pot.released {
            return Ok(id.clone());
        }
        if pot.settled {
            return Err(format!(
                "epoch {epoch} is mined and its ehash is claimable: nothing to release"
            ));
        }
        pot.tih_per = pot
            .available()
            .into_keys()
            .filter_map(|u| tih_per.get(&u).map(|r| (u, *r)))
            .collect();
        pot.short = !pot.tih_per.is_empty();
        pot.released = true;
        pot.settled = true;
        pot.covered = true;
        let id = id.clone();
        if g.active.as_deref() == Some(id.as_str()) {
            g.active = None;
        }
        self.save(&g);
        Ok(id)
    }

    /// The ehash reserve.
    pub fn reserve(&self) -> Reserve {
        self.inner.lock().unwrap().reserve.clone()
    }

    /// File ehash for the reserve, held at pool mint `mint`.
    pub fn deposit_reserve(&self, mint: &str, unit: &str, proofs: Proofs) {
        if proofs.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let r = &mut g.reserve;
        r.unit_mints.insert(unit.to_string(), mint.to_string());
        *r.earned.entry(unit.to_string()).or_default() += total(&proofs);
        r.units.entry(unit.to_string()).or_default().extend(proofs);
        self.save(&g);
    }

    /// Record redemption `id` mining `tih` into the reserve.
    pub fn add_reserve_tranche(&self, id: &str, tih: u64) {
        let mut g = self.inner.lock().unwrap();
        if !g.reserve.tranches.iter().any(|t| t == id) {
            g.reserve.tranches.push(id.to_string());
            g.reserve.opened_tih += tih;
            self.save(&g);
        }
    }

    /// Whether redemption `id` is one of the mine's own into the reserve.
    pub fn is_reserve_tranche(&self, id: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .reserve
            .tranches
            .iter()
            .any(|t| t == id)
    }

    /// Seed `keyset_id`'s newly sealed pot from the reserve: move the
    /// reserve's ehash, valued at `rates` (TiH per ehash at each unit's
    /// share scale), into it up to what the epoch owes
    /// ([`crate::reserve::pick`]). Answers the TiH of work moved. Only a
    /// pot nothing was mined for yet is seeded.
    pub fn seed(&self, keyset_id: &str, rates: &BTreeMap<String, u64>) -> Result<u64, String> {
        let mut g = self.inner.lock().unwrap();
        let g = &mut *g;
        let pot = g.pots.get_mut(keyset_id).ok_or("no pot for that keyset")?;
        if pot.seeded_tih > 0 || pot.opened_tih > 0 || pot.settled {
            return Ok(0);
        }
        let (picked, tih) = crate::reserve::pick(&g.reserve.units, rates, pot.owed_tih);
        if tih == 0 {
            return Ok(0);
        }
        for (unit, proofs) in picked {
            let keep: Vec<_> = proofs.iter().map(|p| p.secret.clone()).collect();
            if let Some(held) = g.reserve.units.get_mut(&unit) {
                held.retain(|p| !keep.contains(&p.secret));
                if held.is_empty() {
                    g.reserve.units.remove(&unit);
                }
            }
            if let Some(m) = g.reserve.unit_mints.get(&unit) {
                pot.unit_mints.insert(unit.clone(), m.clone());
            }
            *pot.earned.entry(unit.clone()).or_default() += total(&proofs);
            pot.units.entry(unit).or_default().extend(proofs);
        }
        pot.seeded_tih = tih;
        *g.reserve.seeded.entry(pot.epoch).or_default() += tih;
        self.save(g);
        Ok(tih)
    }

    /// Work owed by sealed epochs that no redemption mines yet (waiting
    /// their turn): owed, but not counted as an open redemption.
    pub fn queued_tih(&self) -> u64 {
        self.inner
            .lock()
            .unwrap()
            .pots
            .values()
            .filter(|p| !p.settled && !p.released)
            .map(|p| {
                p.owed_tih
                    .saturating_sub(p.opened_tih)
                    .saturating_sub(p.seeded_tih)
            })
            .sum()
    }

    /// The pot being mined, if one is.
    pub fn active(&self) -> Option<String> {
        self.inner.lock().unwrap().active.clone()
    }

    /// The pot whose turn it is: the one being mined until it settles,
    /// then the oldest epoch not settled (a new one, or an old one with
    /// late change to mine). None when every pot is settled.
    pub fn take_turn(&self) -> Option<String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(id) = &g.active {
            if g.pots.get(id).is_some_and(|p| !p.settled) {
                return Some(id.clone());
            }
        }
        let next = g
            .pots
            .iter()
            .filter(|(_, p)| !p.settled)
            .min_by_key(|(_, p)| p.epoch)
            .map(|(id, _)| id.clone());
        if g.active != next {
            g.active = next.clone();
            self.save(&g);
        }
        next
    }
}

/// Melt method that claims a sealed epoch's share of the pool's pay.
pub const METHOD: &str = "expired";

/// Request string of an `expired` melt (JSON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRequest {
    /// The ended epoch whose vouchers are spent.
    pub epoch: u64,
    /// TiH spent: every input, no change.
    pub amount_tih: u64,
    /// Makes two otherwise identical requests distinct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
}

impl ClaimRequest {
    pub fn parse(request: &str) -> Result<Self, cdk::cdk_payment::Error> {
        let req: Self = serde_json::from_str(request)
            .map_err(|e| cdk::cdk_payment::Error::Custom(format!("bad claim request: {e}")))?;
        if req.amount_tih == 0 {
            return Err(cdk::cdk_payment::Error::Custom(
                "amount_tih must be positive".into(),
            ));
        }
        Ok(req)
    }
}

impl Pots {
    /// The keyset of sealed epoch `epoch`.
    pub fn keyset_of(&self, epoch: u64) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .pots
            .iter()
            .find(|(_, p)| p.epoch == epoch)
            .map(|(k, _)| k.clone())
    }
}

/// Melt backend for method [`METHOD`]: spends a sealed epoch's vouchers
/// into a claim on its pot. The claim id is the request's hash
/// ([`crate::epoch::conversion_id`]).
#[derive(Debug, Clone)]
pub struct ExpiredClaimer {
    pots: std::sync::Arc<Pots>,
}

impl ExpiredClaimer {
    pub fn new(pots: std::sync::Arc<Pots>) -> Self {
        Self { pots }
    }

    fn request(
        unit: &cdk::nuts::CurrencyUnit,
        options: cdk::cdk_payment::OutgoingPaymentOptions,
    ) -> Result<String, cdk::cdk_payment::Error> {
        use cdk::cdk_payment::{Error, OutgoingPaymentOptions};
        if *unit != crate::payment::tih_unit() {
            return Err(Error::UnsupportedUnit);
        }
        let OutgoingPaymentOptions::Custom(custom) = options else {
            return Err(Error::UnsupportedPaymentOption);
        };
        if custom.method != METHOD {
            return Err(Error::UnsupportedPaymentOption);
        }
        Ok(custom.request)
    }

    fn pot_for(&self, epoch: u64) -> Result<(String, Pot), cdk::cdk_payment::Error> {
        let k = self.pots.keyset_of(epoch).ok_or_else(|| {
            cdk::cdk_payment::Error::Custom(format!(
                "epoch {epoch} has not been mined into the pool"
            ))
        })?;
        let pot = self.pots.get(&k).expect("listed");
        Ok((k, pot))
    }
}

#[async_trait::async_trait]
impl cdk::cdk_payment::MintPayment for ExpiredClaimer {
    type Err = cdk::cdk_payment::Error;

    async fn get_settings(&self) -> Result<cdk::cdk_payment::SettingsResponse, Self::Err> {
        let mut custom = std::collections::HashMap::new();
        custom.insert(METHOD.to_string(), "{}".to_string());
        Ok(cdk::cdk_payment::SettingsResponse {
            unit: crate::payment::tih_unit().to_string(),
            bolt11: None,
            bolt12: None,
            onchain: None,
            custom,
        })
    }

    async fn create_incoming_payment_request(
        &self,
        _options: cdk::cdk_payment::IncomingPaymentOptions,
    ) -> Result<cdk::cdk_payment::CreateIncomingPaymentResponse, Self::Err> {
        Err(cdk::cdk_payment::Error::UnsupportedPaymentOption)
    }

    async fn get_payment_quote(
        &self,
        unit: &cdk::nuts::CurrencyUnit,
        options: cdk::cdk_payment::OutgoingPaymentOptions,
    ) -> Result<cdk::cdk_payment::PaymentQuoteResponse, Self::Err> {
        let request = Self::request(unit, options)?;
        let req = ClaimRequest::parse(&request)?;
        let (_, pot) = self.pot_for(req.epoch)?;
        check_claim(&pot, req.amount_tih).map_err(cdk::cdk_payment::Error::Custom)?;
        Ok(cdk::cdk_payment::PaymentQuoteResponse {
            request_lookup_id: Some(lookup(&crate::epoch::conversion_id(&request))),
            amount: cdk::Amount::new(req.amount_tih, unit.clone()),
            fee: cdk::Amount::new(0, unit.clone()),
            state: cdk::nuts::MeltQuoteState::Unpaid,
            extra_json: Some(serde_json::json!({ "share": pot.share_of(req.amount_tih) })),
            estimated_blocks: None,
            fee_options: None,
        })
    }

    async fn make_payment(
        &self,
        unit: &cdk::nuts::CurrencyUnit,
        options: cdk::cdk_payment::OutgoingPaymentOptions,
    ) -> Result<cdk::cdk_payment::MakePaymentResponse, Self::Err> {
        let request = Self::request(unit, options)?;
        let req = ClaimRequest::parse(&request)?;
        let (keyset, _) = self.pot_for(req.epoch)?;
        let id = crate::epoch::conversion_id(&request);
        let c = self
            .pots
            .claim(&keyset, &id, req.amount_tih)
            .map_err(cdk::cdk_payment::Error::Custom)?;
        tracing::info!(claim = %id, epoch = req.epoch, amount_tih = c.amount_tih, share = ?c.share, "expired vouchers claimed");
        Ok(cdk::cdk_payment::MakePaymentResponse {
            payment_lookup_id: lookup(&id),
            payment_proof: None,
            status: cdk::nuts::MeltQuoteState::Paid,
            total_spent: cdk::Amount::new(c.amount_tih, unit.clone()),
        })
    }

    async fn wait_payment_event(
        &self,
    ) -> Result<futures::stream::BoxStream<'static, cdk::cdk_payment::Event>, Self::Err> {
        // Must stay open: see `HashrateMelter::wait_payment_event`.
        Ok(Box::pin(futures::stream::pending()))
    }

    fn is_payment_event_stream_active(&self) -> bool {
        false
    }

    fn cancel_payment_event_stream(&self) {}

    async fn check_incoming_payment_status(
        &self,
        _payment_identifier: &cdk::cdk_payment::PaymentIdentifier,
    ) -> Result<Vec<cdk::cdk_payment::WaitPaymentResponse>, Self::Err> {
        Ok(Vec::new())
    }

    async fn check_outgoing_payment(
        &self,
        payment_identifier: &cdk::cdk_payment::PaymentIdentifier,
    ) -> Result<cdk::cdk_payment::MakePaymentResponse, Self::Err> {
        let cdk::cdk_payment::PaymentIdentifier::CustomId(id) = payment_identifier else {
            return Err(cdk::cdk_payment::Error::Custom(
                "expired expects a custom lookup id".into(),
            ));
        };
        let (status, amount) = match self.pots.find_claim(id) {
            Some((_, p)) => (cdk::nuts::MeltQuoteState::Paid, p.claims[id].amount_tih),
            None => (cdk::nuts::MeltQuoteState::Unpaid, 0),
        };
        Ok(cdk::cdk_payment::MakePaymentResponse {
            payment_lookup_id: payment_identifier.clone(),
            payment_proof: None,
            status,
            total_spent: cdk::Amount::new(amount, crate::payment::tih_unit()),
        })
    }
}

fn lookup(id: &str) -> cdk::cdk_payment::PaymentIdentifier {
    cdk::cdk_payment::PaymentIdentifier::CustomId(id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdk::nuts::{Id, Proof, PublicKey, SecretKey};
    use cdk::secret::Secret;
    use std::str::FromStr;

    fn proof(amount: u64) -> Proof {
        let c: PublicKey = SecretKey::generate().public_key();
        Proof::new(
            amount.into(),
            Id::from_str("009a1f293253e41e").unwrap(),
            Secret::generate(),
            c,
        )
    }

    #[test]
    fn the_reserve_seeds_a_new_pot_and_queued_work_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.json");
        let pots = Pots::open(Some(path.clone())).unwrap();
        // Nothing held: nothing to seed, and the reserve owes no one.
        assert!(pots.reserve().held().is_empty());
        pots.add_reserve_tranche("r0", 2_000);
        pots.add_reserve_tranche("r0", 2_000);
        assert_eq!(pots.reserve().opened_tih, 2_000);
        assert!(pots.is_reserve_tranche("r0"));
        assert!(!pots.is_reserve_tranche("r1"));
        pots.deposit_reserve("https://pool", "day1", vec![proof(32), proof(8), proof(1)]);
        pots.deposit_reserve("https://pool", "day1", vec![]);
        assert_eq!(pots.reserve().earned["day1"], 41);

        // Epoch 9 owes 1,100 TiH; at 32 TiH per ehash the 32 (1,024) fits,
        // the 8 (256) doesn't, the 1 (32) does.
        pots.open_epoch("k9", 9, 1_100);
        assert_eq!(pots.queued_tih(), 1_100);
        let rates: BTreeMap<String, u64> = [("day1".to_string(), 32)].into();
        assert_eq!(pots.seed("k9", &rates).unwrap(), 1_056);
        let pot = pots.get("k9").unwrap();
        assert_eq!(pot.seeded_tih, 1_056);
        assert_eq!(pot.held()["day1"], 33);
        assert_eq!(pot.earned["day1"], 33);
        assert_eq!(pot.unit_mints["day1"], "https://pool");
        assert_eq!(pots.reserve().held()["day1"], 8);
        assert_eq!(pots.reserve().seeded[&9], 1_056);
        // Only the rest is waiting to be mined.
        assert_eq!(pots.queued_tih(), 44);
        // A pot is seeded once.
        assert_eq!(pots.seed("k9", &rates).unwrap(), 0);
        assert!(pots.seed("nope", &rates).is_err());
        // A pot already mining isn't seeded; nor is one with no rate.
        pots.open_epoch("k10", 10, 5_000);
        assert_eq!(pots.seed("k10", &BTreeMap::new()).unwrap(), 0);
        pots.add_tranche("k10", "t", 5_000).unwrap();
        assert_eq!(pots.seed("k10", &rates).unwrap(), 0);
        assert_eq!(pots.queued_tih(), 44);
        // The last proof of a unit leaves the unit.
        pots.open_epoch("k11", 11, 10_000);
        assert_eq!(pots.seed("k11", &rates).unwrap(), 256);
        assert!(pots.reserve().held().is_empty());
        assert!(!pots.reserve().units.contains_key("day1"));
        // Kept across a restart.
        let again = Pots::open(Some(path)).unwrap();
        assert_eq!(again.reserve().seeded.len(), 2);
        assert_eq!(again.get("k9").unwrap().seeded_tih, 1_056);
    }

    #[test]
    fn pro_rata_rounds_down_and_last_takes_all() {
        assert_eq!(pro_rata(100, 1, 3), 33);
        assert_eq!(pro_rata(100, 3, 3), 100);
        assert_eq!(pro_rata(100, 5, 3), 100);
        assert_eq!(pro_rata(100, 1, 0), 100);
        assert_eq!(pro_rata(u64::MAX, u64::MAX - 1, u64::MAX), u64::MAX - 1);
    }

    #[test]
    fn share_follows_what_is_left() {
        let pots = Pots::open(None).unwrap();
        pots.open_epoch("ks", 470, 3 * 1024);
        pots.deposit("ks", "hash_a_1", vec![proof(64), proof(32)])
            .unwrap();
        pots.deposit("ks", "hash_a_2", vec![proof(1)]).unwrap();
        let pot = pots.get("ks").unwrap();
        assert_eq!(pot.held()["hash_a_1"], 96);
        // A third of the owed TiH gets a third of each unit, rounded down
        // (unit 2's single ehash rounds to nothing and is left out).
        let s = pot.share_of(1024);
        assert_eq!(s.get("hash_a_1"), Some(&32));
        assert_eq!(s.get("hash_a_2"), None);
        // Claiming the rest takes everything.
        assert_eq!(pot.share_of(3 * 1024)["hash_a_2"], 1);
    }

    #[test]
    fn open_is_idempotent_and_owed_grows_with_change() {
        let pots = Pots::open(None).unwrap();
        pots.open_epoch("ks", 470, 100);
        pots.settle("ks").unwrap();
        assert_eq!(pots.open_epoch("ks", 470, 5).owed_tih, 100);
        pots.set_owed("ks", 90).unwrap();
        assert!(pots.get("ks").unwrap().settled, "owed never shrinks");
        pots.set_owed("ks", 120).unwrap();
        let pot = pots.get("ks").unwrap();
        assert_eq!(pot.owed_tih, 120);
        assert!(!pot.settled, "more work to mine reopens the epoch");
        assert_eq!(pots.unclaimed_tih(), 120);
        assert!(pots.set_owed("nope", 1).is_err());
        assert!(pots.add_tranche("nope", "r", 1).is_err());
        assert!(pots.set_mined("nope", None).is_err());
        assert!(pots.deposit("nope", "u", vec![proof(1)]).is_err());
        assert!(pots.deposit("nope", "u", vec![]).is_ok());
        assert!(pots.settle("nope").is_err());
        assert_eq!(pots.all().len(), 1);
    }

    #[test]
    fn pots_take_turns_oldest_first() {
        let pots = Pots::open(None).unwrap();
        assert_eq!(pots.take_turn(), None);
        pots.open_epoch("b", 471, 10);
        assert_eq!(pots.take_turn().as_deref(), Some("b"));
        // An older epoch reopened by late change waits its turn.
        pots.open_epoch("a", 470, 10);
        assert_eq!(pots.take_turn().as_deref(), Some("b"));
        assert_eq!(pots.active().as_deref(), Some("b"));
        pots.settle("b").unwrap();
        assert_eq!(pots.active(), None);
        assert_eq!(pots.take_turn().as_deref(), Some("a"));
        pots.settle("a").unwrap();
        assert_eq!(pots.take_turn(), None);
        // Late change on b reopens it: its turn again.
        pots.set_owed("b", 20).unwrap();
        assert_eq!(pots.take_turn().as_deref(), Some("b"));
    }

    #[test]
    fn tranches_mined_since_and_proven() {
        let pots = Pots::open(None).unwrap();
        pots.open_epoch("ks", 470, 100);
        pots.add_tranche("ks", "r1", 100).unwrap();
        pots.add_tranche("ks", "r1", 100).unwrap();
        pots.set_mined("ks", Some(5)).unwrap();
        pots.add_tranche("ks", "r2", 20).unwrap();
        let pot = pots.get("ks").unwrap();
        assert_eq!(pot.tranches, ["r1", "r2"]);
        assert_eq!(pot.opened_tih, 120);
        assert_eq!(pot.mined_ms, None, "a new tranche is still to mine");
        assert_eq!(pots.since_epoch(471), 471);
        assert_eq!(pots.since_epoch(480), 471);
        pots.raise_proven(5.0);
        pots.raise_proven(3.0);
        pots.raise_proven(f64::NAN);
        assert_eq!(pots.proven_hps(), 5.0);
    }

    #[test]
    fn the_operator_can_restart_since_and_each_pool_mint_proves_its_rate() {
        let pots = Pots::open(None).unwrap();
        assert_eq!(pots.since(), None);
        assert_eq!(pots.since_epoch(470), 470);
        pots.restart_since();
        pots.restart_since();
        assert_eq!(pots.since(), None);
        assert_eq!(pots.since_epoch(475), 475);
        // Per mint, falling back to the rate proven before mints were kept.
        pots.raise_proven(5.0);
        assert_eq!(pots.proven_hps_at("https://a"), 5.0);
        pots.raise_proven_at("https://a", 3.0);
        pots.raise_proven_at("https://a", 8.0);
        pots.raise_proven_at("https://a", f64::NAN);
        assert_eq!(pots.proven_hps_at("https://a"), 8.0);
        assert_eq!(pots.proven_hps_at("https://b"), 5.0);
        pots.add_mined_mint("https://b");
        pots.add_mined_mint("https://a");
        pots.add_mined_mint("https://b");
        assert_eq!(pots.mined_mints(), ["https://a", "https://b"]);
        // Ehash from a backup pool remembers its mint.
        pots.open_epoch("ks", 470, 100);
        pots.deposit_from("ks", Some("https://b"), "u2", vec![proof(8)])
            .unwrap();
        pots.deposit("ks", "u1", vec![proof(4)]).unwrap();
        let pot = pots.get("ks").unwrap();
        assert_eq!(
            pot.unit_mints.get("u2").map(String::as_str),
            Some("https://b")
        );
        assert_eq!(pot.unit_mints.get("u1"), None);
    }

    #[test]
    fn claims_wait_for_the_pot_and_take_their_share() {
        let pots = Pots::open(None).unwrap();
        pots.open_epoch("ks", 470, 3 * 1024);
        pots.deposit("ks", "u", vec![proof(64), proof(32)]).unwrap();
        let e = pots.claim("ks", "c1", 1024).unwrap_err();
        assert!(e.contains("still being mined"), "{e}");
        pots.settle("ks").unwrap();
        assert!(pots.claim("ks", "c1", 0).is_err());
        assert!(pots.claim("ks", "c1", 4 * 1024).is_err());
        assert!(pots.claim("nope", "c1", 1).is_err());
        let c = pots.claim("ks", "c1", 1024).unwrap();
        assert_eq!(c.share["u"], 32);
        assert!(!c.done());
        // The same id is the same claim; it isn't counted twice.
        assert_eq!(pots.claim("ks", "c1", 1024).unwrap(), c);
        let pot = pots.get("ks").unwrap();
        assert_eq!(pot.claimed_tih, 1024);
        // What c1 is owed is set aside: the next claim splits the rest.
        assert_eq!(pot.available()["u"], 64);
        assert_eq!(pot.share_of(1024)["u"], 32);
        assert_eq!(pots.find_claim("c1").unwrap().0, "ks");
        assert_eq!(pots.keyset_of(470).as_deref(), Some("ks"));
        assert_eq!(pots.keyset_of(1), None);
        // A tiny claim's share rounds to nothing.
        pots.open_epoch("ks2", 471, 1 << 20);
        pots.deposit("ks2", "u", vec![proof(1)]).unwrap();
        pots.settle("ks2").unwrap();
        let e = pots.claim("ks2", "c2", 1).unwrap_err();
        assert!(e.contains("rounds to nothing"), "{e}");
    }

    #[test]
    fn coverage_tops_up_what_the_pool_did_not_pay_for() {
        // 1,543 ehash × 32 TiH against 51,595 owed: the live epoch 485.
        assert_eq!(
            coverage(51_595, 0, Some((1_543 * 32, 32))),
            Coverage::TopUp(2_219)
        );
        // Within one ehash, or more than owed: covered.
        assert_eq!(coverage(100, 0, Some((69, 32))), Coverage::Covered);
        assert_eq!(coverage(100, 0, Some((200, 32))), Coverage::Covered);
        // Can't count the pay as work: settle on the work sent.
        assert_eq!(coverage(100, 0, None), Coverage::Unknown);
        // Top-ups stop at half of what is owed.
        assert_eq!(coverage(1000, 300, Some((800, 1))), Coverage::TopUp(200));
        assert_eq!(coverage(1000, 400, Some((700, 1))), Coverage::GiveUp(300));
    }

    #[test]
    fn earned_counts_every_deposit_and_old_pots_are_counted_on_open() {
        let pots = Pots::open(None).unwrap();
        pots.open_epoch("ks", 470, 64);
        pots.deposit("ks", "u", vec![proof(4), proof(2)]).unwrap();
        pots.deposit("ks", "v", vec![proof(1)]).unwrap();
        assert_eq!(
            pots.get("ks").unwrap().earned,
            [("u".to_string(), 6), ("v".to_string(), 1)].into()
        );

        // A pot filed before `earned` was kept: what it holds, what claims
        // were handed, and what a split under way took out.
        let mut pot = Pot {
            epoch: 471,
            owed_tih: 10,
            settled: true,
            ..Default::default()
        };
        pot.units.insert("u".into(), vec![proof(8)]);
        pot.claims.insert(
            "paid".into(),
            Claim {
                amount_tih: 1,
                share: [("u".to_string(), 2), ("w".to_string(), 3)].into(),
                tokens: [("u".to_string(), "t".to_string())].into(),
                inflight: None,
            },
        );
        pot.claims.insert(
            "splitting".into(),
            Claim {
                amount_tih: 1,
                share: [("w".to_string(), 1)].into(),
                tokens: Default::default(),
                inflight: Some((
                    "w".into(),
                    SplitPlan {
                        inputs: vec![proof(4)],
                        keyset: cdk::nuts::KeySet {
                            id: Id::from_str("009a1f293253e41e").unwrap(),
                            unit: cdk::nuts::CurrencyUnit::Custom("w".into()),
                            active: None,
                            keys: cdk::nuts::Keys::new(Default::default()),
                            input_fee_ppk: 0,
                            final_expiry: None,
                        },
                        parts: vec![],
                    },
                )),
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("expired-ehash.json");
        let file = Persisted {
            pots: [("old".to_string(), pot)].into(),
            ..Default::default()
        };
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        let pots = Pots::open(Some(path)).unwrap();
        let pot = pots.get("old").unwrap();
        assert_eq!(
            pot.earned,
            [("u".to_string(), 10), ("w".to_string(), 4)].into()
        );
        assert!(pot.settled && !pot.covered);

        // Reopened once to be checked; settling marks it checked.
        assert_eq!(pots.reopen_unchecked(), [471]);
        assert!(!pots.get("old").unwrap().settled);
        assert!(pots.reopen_unchecked().is_empty());
        pots.add_topup("old", "r1", 5).unwrap();
        pots.add_topup("old", "r1", 5).unwrap();
        pots.set_mined("old", Some(1)).unwrap();
        pots.add_topup("old", "r2", 3).unwrap();
        let pot = pots.get("old").unwrap();
        assert_eq!(
            (pot.topup_tih, pot.tranches.len(), pot.mined_ms),
            (8, 2, None)
        );
        assert!(pots.add_topup("nope", "r", 1).is_err());
        pots.settle("old").unwrap();
        assert!(pots.get("old").unwrap().covered);
        assert!(pots.reopen_unchecked().is_empty());
    }

    #[test]
    fn a_short_pot_pays_full_value_until_its_ehash_runs_out() {
        let pots = Pots::open(None).unwrap();
        pots.open_epoch("ks", 470, 1000);
        pots.open_epoch("other", 471, 10);
        pots.deposit("ks", "u1", vec![proof(8)]).unwrap();
        pots.deposit("ks", "u2", vec![proof(4)]).unwrap();
        // Being mined: holders wait for the ehash.
        assert!(!pots.all_rolling(["ks"]));
        assert!(!pots.all_rolling(["not-sealed"]), "nothing sealed");
        assert_eq!(pots.count_rolled("ks", 1000).unwrap(), 0, "all still out");
        // Without rates a short settle is a plain one: pro rata.
        pots.settle_short("other", BTreeMap::new()).unwrap();
        assert!(!pots.get("other").unwrap().short);
        pots.settle_short("ks", [("u1".into(), 32), ("u2".into(), 64)].into())
            .unwrap();
        let pot = pots.get("ks").unwrap();
        assert!(!pot.rolls_forward(), "ehash to claim");
        // 8 × 32 + 4 × 64 = 512 TiH worth, against 1,000 owed.
        assert_eq!(pot.claimable_tih(), 512);
        assert_eq!(pot.share_of(100), [("u1".to_string(), 3)].into());
        assert_eq!(
            pot.share_of(512),
            [("u1".to_string(), 8), ("u2".to_string(), 4)].into()
        );
        assert!(check_claim(&pot, 513).is_err());
        pots.claim("ks", "c", 512).unwrap();
        let pot = pots.get("ks").unwrap();
        assert!(pot.rolling());
        assert!(pots.all_rolling(["ks", "not-sealed"]));
        assert!(!pots.all_rolling(["ks", "other"]));
        // 488 TiH still out, of 488 unclaimed: nothing rolled yet; then 300
        // converted.
        assert_eq!(pots.count_rolled("ks", 488).unwrap(), 0);
        assert_eq!(pots.count_rolled("ks", 188).unwrap(), 300);
        assert_eq!(pots.get("ks").unwrap().unclaimed_tih(), 188);
        assert!(pots.count_rolled("nope", 0).is_err());
        assert!(pots.settle_short("nope", BTreeMap::new()).is_err());
    }

    #[test]
    fn a_stall_is_flagged_after_a_while_and_progress_clears_it() {
        let pots = Pots::open(None).unwrap();
        assert_eq!(pots.stalled(0, 10), None);
        pots.note_progress(Some("a"), 100);
        pots.note_progress(Some("b"), 105);
        assert_eq!(pots.stalled(109, 10), None);
        assert_eq!(pots.stalled(110, 10), Some((100, "b".to_string())));
        pots.note_progress(None, 111);
        assert_eq!(pots.stalled(500, 10), None);
    }

    #[test]
    fn the_operator_releases_an_epoch_to_one_to_one() {
        let pots = Pots::open(None).unwrap();
        pots.open_epoch("ks", 470, 100);
        pots.open_epoch("done", 471, 10);
        pots.settle("done").unwrap();
        let none = BTreeMap::new();
        assert!(pots.release(469, &none).is_err());
        assert!(pots.release(471, &none).unwrap_err().contains("claimable"));
        assert_eq!(pots.take_turn().as_deref(), Some("ks"));
        assert_eq!(pots.release(470, &none).unwrap(), "ks");
        assert_eq!(pots.release(470, &none).unwrap(), "ks", "again: the same");
        let pot = pots.get("ks").unwrap();
        // No ehash: everything converts.
        assert!(pot.released && pot.settled && pot.rolls_forward());
        assert_eq!(pots.active(), None);
        assert_eq!(pots.take_turn(), None, "not mined any more");
        assert!(pots.all_rolling(["ks"]));
        assert!(check_claim(&pot, 1).unwrap_err().contains("released"));
        // Late change doesn't reopen it; it converts too.
        pots.set_owed("ks", 150).unwrap();
        assert!(pots.get("ks").unwrap().settled);
        assert!(pots.reopen_unchecked().is_empty());
    }

    #[test]
    fn a_released_epoch_pays_its_ehash_first_then_converts() {
        let pots = Pots::open(None).unwrap();
        pots.open_epoch("ks", 470, 1000);
        pots.deposit("ks", "a", vec![proof(8)]).unwrap();
        pots.deposit("ks", "b", vec![proof(4)]).unwrap();
        // The rates last read: unit b's pool never answered.
        assert!(pots.known_rates().is_empty());
        pots.note_rates(&BTreeMap::from([("a".to_string(), 32)]));
        pots.note_rates(&BTreeMap::from([("a".to_string(), 32)]));
        assert_eq!(pots.known_rates()["a"], 32);
        pots.release(470, &pots.known_rates()).unwrap();
        let pot = pots.get("ks").unwrap();
        // 8 ehash of a at 32 TiH: 256 TiH to claim at full value; b can't
        // be valued and stays with the mine.
        assert!(pot.released && pot.short && pot.full_value());
        assert_eq!(pot.tih_per, BTreeMap::from([("a".to_string(), 32)]));
        assert_eq!(pot.claimable_tih(), 256);
        assert!(!pot.rolls_forward(), "ehash to claim first");
        assert!(!pots.all_rolling(["ks"]));
        assert!(check_claim(&pot, 64).is_ok());
        assert_eq!(pot.share_of(64)["a"], 2);
        pots.claim("ks", "c", 256).unwrap();
        let pot = pots.get("ks").unwrap();
        assert!(pot.rolling() && pot.rolls_forward(), "used up: converts");
        assert!(check_claim(&pot, 32).unwrap_err().contains("used up"));
    }

    #[test]
    fn a_split_takes_the_unit_out_until_it_finishes() {
        let pots = Pots::open(None).unwrap();
        pots.open_epoch("ks", 470, 2);
        let inputs = vec![proof(4)];
        pots.deposit("ks", "u", inputs.clone()).unwrap();
        pots.settle("ks").unwrap();
        pots.claim("ks", "c", 1).unwrap();
        let plan = |inputs: Proofs| SplitPlan {
            inputs,
            keyset: cdk::nuts::KeySet {
                id: Id::from_str("009a1f293253e41e").unwrap(),
                unit: cdk::nuts::CurrencyUnit::Custom("u".into()),
                active: None,
                keys: cdk::nuts::Keys::new(Default::default()),
                input_fee_ppk: 0,
                final_expiry: None,
            },
            parts: vec![],
        };
        // The pot changed since the plan was read: nothing taken.
        assert!(!pots
            .begin_split("ks", "c", "u", plan(vec![proof(4)]))
            .unwrap());
        assert!(pots
            .begin_split("ks", "c", "u", plan(inputs.clone()))
            .unwrap());
        assert!(pots.get("ks").unwrap().units.is_empty());
        assert!(pots.begin_split("ks", "nope", "u", plan(vec![])).is_err());
        assert!(pots.begin_split("nope", "c", "u", plan(vec![])).is_err());
        pots.finish_unit("ks", "c", "u", "cashuB...".into(), vec![proof(2)])
            .unwrap();
        let pot = pots.get("ks").unwrap();
        assert!(pot.claims["c"].done());
        assert_eq!(pot.claims["c"].inflight, None);
        assert_eq!(pot.held()["u"], 2);
        assert!(pots
            .finish_unit("ks", "x", "u", String::new(), vec![])
            .is_err());
        assert!(pots
            .finish_unit("x", "c", "u", String::new(), vec![])
            .is_err());
    }

    #[test]
    fn claim_requests_parse() {
        let r = ClaimRequest::parse(r#"{"epoch":10,"amount_tih":5,"nonce":"n"}"#).unwrap();
        assert_eq!((r.epoch, r.amount_tih), (10, 5));
        assert!(ClaimRequest::parse(r#"{"epoch":10,"amount_tih":0}"#).is_err());
        assert!(ClaimRequest::parse(r#"{"epoch":10,"amount_tih":1,"x":1}"#).is_err());
    }

    #[tokio::test]
    async fn the_claimer_quotes_records_and_refuses() {
        use cdk::cdk_payment::{
            CustomOutgoingPaymentOptions, MintPayment, OutgoingPaymentOptions, PaymentIdentifier,
        };
        let pots = std::sync::Arc::new(Pots::open(None).unwrap());
        let c = ExpiredClaimer::new(pots.clone());
        let opts = |method: &str, request: &str| {
            OutgoingPaymentOptions::Custom(Box::new(CustomOutgoingPaymentOptions {
                method: method.into(),
                request: request.into(),
                max_fee_amount: None,
                timeout_secs: None,
                melt_options: None,
                extra_json: None,
                amount: None,
                quote_id: cdk::mint::QuoteId::new(),
            }))
        };
        let tih = crate::payment::tih_unit();
        let req = r#"{"epoch":470,"amount_tih":1024}"#;
        assert!(c.get_settings().await.unwrap().custom.contains_key(METHOD));
        assert!(c
            .get_payment_quote(&cdk::nuts::CurrencyUnit::Sat, opts(METHOD, req))
            .await
            .is_err());
        assert!(c.get_payment_quote(&tih, opts("epoch", req)).await.is_err());
        // No pot for the epoch.
        assert!(c.get_payment_quote(&tih, opts(METHOD, req)).await.is_err());
        pots.open_epoch("ks", 470, 2048);
        pots.deposit("ks", "u", vec![proof(64)]).unwrap();
        // Not settled.
        assert!(c.get_payment_quote(&tih, opts(METHOD, req)).await.is_err());
        pots.settle("ks").unwrap();
        let q = c.get_payment_quote(&tih, opts(METHOD, req)).await.unwrap();
        assert_eq!(q.amount.value(), 1024);
        let paid = c.make_payment(&tih, opts(METHOD, req)).await.unwrap();
        assert_eq!(paid.status, cdk::nuts::MeltQuoteState::Paid);
        let st = c
            .check_outgoing_payment(&paid.payment_lookup_id)
            .await
            .unwrap();
        assert_eq!(st.total_spent.value(), 1024);
        let none = c
            .check_outgoing_payment(&PaymentIdentifier::CustomId("x".into()))
            .await
            .unwrap();
        assert_eq!(none.status, cdk::nuts::MeltQuoteState::Unpaid);
        assert!(c
            .check_outgoing_payment(&PaymentIdentifier::Label("x".into()))
            .await
            .is_err());
        assert!(c
            .check_incoming_payment_status(&PaymentIdentifier::CustomId("x".into()))
            .await
            .unwrap()
            .is_empty());
        assert!(!c.is_payment_event_stream_active());
        c.cancel_payment_event_stream();
        let _ = c.wait_payment_event().await.unwrap();
    }

    #[test]
    fn survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("expired-ehash.json");
        {
            let pots = Pots::open(Some(path.clone())).unwrap();
            pots.open_epoch("ks", 470, 64);
            pots.deposit("ks", "hash_a_1", vec![proof(8)]).unwrap();
        }
        let pots = Pots::open(Some(path)).unwrap();
        assert_eq!(pots.get("ks").unwrap().held()["hash_a_1"], 8);
        assert_eq!(pots.get("ks").unwrap().unclaimed_tih(), 64);
    }

    #[test]
    fn a_save_that_fails_is_logged_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the file should be: the rename fails.
        let path = dir.path().join("taken");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("x"), b"").unwrap();
        let pots = Pots {
            path: Some(path),
            inner: Mutex::new(Persisted::default()),
        };
        pots.open_epoch("ks", 1, 1);
        assert!(pots.get("ks").is_some());
    }
}
