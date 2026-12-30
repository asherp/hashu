//! One TiH keyset per difficulty epoch (#126).
//!
//! With epochs on, the mint's active TiH keyset is the current epoch's:
//! every rail (Lightning, USDT, USDC) issues vouchers dated to the epoch
//! the network is mining. When the chain enters a new epoch the mint
//! rotates to a new keyset, and the old one stays valid for swaps and
//! redemptions: an expired voucher never lapses.
//!
//! - **Keys.** cdk derives keyset `i` of a unit at `m/129372'/<unit>'/i'`
//!   and each rotation takes the next index. Epoch `N`'s keyset is the one
//!   at `anchor.index + (N − anchor.epoch)`, so the keysets of epochs that
//!   have not started yet are known now: [`Epochs::keyset_for`] derives
//!   them from the seed the same way cdk will when the epoch arrives.
//!   Vouchers dated to a future epoch are signed with that key here, and
//!   cdk accepts them once it rotates to it: not before the epoch starts.
//! - **Swaps before the epoch.** Future keysets stay inactive, so no
//!   wallet issues into one by accident. A swap whose inputs and outputs
//!   all name the same future keyset is checked and signed here
//!   ([`Epochs::swap_future`]): future vouchers can change hands before
//!   their epoch, between wallets that keep the inputs' keyset (Hashu's),
//!   and never leave their epoch.
//! - **Conversion.** Melt method [`METHOD`] spends vouchers (cdk checks and
//!   marks the proofs) and reserves the same TiH in a target epoch:
//!   `auto` is the current epoch if it has room and otherwise the next
//!   epoch with room ([`hashu_core::epoch::next_available`]); an explicit
//!   epoch, within the horizon ahead, is how later epochs are sold
//!   separately. The wallet then has the outputs signed with that epoch's
//!   key ([`Epochs::sign`]). TiH for TiH: vouchers count work.
//! - **Perpetual vouchers.** Keysets from before epochs were turned on
//!   are perpetual. They stay redeemable as they are, and can convert like
//!   an expired voucher.
//! - **Rotation on schedule.** The mint rotates to the new epoch's keyset
//!   as soon as the clock enters it, open redemptions or not: new
//!   vouchers are always the current epoch's, and the next epoch's
//!   keyset is never left unlisted. A redemption keeps mining across the
//!   boundary. Its change is signed on the keyset its blank outputs named
//!   (NUT-08: every wallet unblinds change with that keyset's keys), which
//!   by then is inactive; cdk's signatory refuses inactive keysets, so
//!   [`EpochSignatory`] signs those itself with the epoch's derived key.
//!   Only melt change reaches it: cdk refuses inactive output keysets on
//!   swaps, mints and melt requests before signing. The change is an
//!   expired voucher, valid as it is, and swaps or converts 1:1 into the
//!   current epoch.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bitcoin::bip32::{ChildNumber, DerivationPath, Xpriv};
use cdk::cdk_database::MintKeysDatabase;
use cdk::cdk_payment::{
    CreateIncomingPaymentResponse, Error, Event, IncomingPaymentOptions, MakePaymentResponse,
    MintPayment, OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse, SettingsResponse,
    WaitPaymentResponse,
};
use cdk::nuts::nut02::KeySetVersion;
use cdk::nuts::{
    BlindSignature, BlindedMessage, CurrencyUnit, Id, KeySet, MeltQuoteState, MintKeySet,
    SpendingConditionVerification, SwapRequest,
};
use cdk::Amount;
use cdk_signatory::signatory::{RotateKeyArguments, Signatory, SignatoryKeySet, SignatoryKeysets};
use futures::stream::{self, BoxStream};
use hashu_core::epoch::{next_available, plan, EpochClock, PlanRow, Supply};
use serde::{Deserialize, Serialize};

use crate::capacity::now_ms;
use crate::payment::tih_unit;

/// Melt method that converts vouchers to another epoch.
pub const METHOD: &str = "epoch";

/// Most epochs ahead of the current one a horizon can reach (two years).
pub const MAX_EPOCHS_AHEAD: u64 = 52;

/// Sales horizon when the seller has set none: one epoch.
pub const DEFAULT_HORIZON_HOURS: f64 = hashu_core::epoch::EPOCH_HOURS;

/// What the planner sells against, from the capacity book and the mint's
/// obligations.
#[derive(Debug, Clone, Default)]
pub struct PlanInput {
    pub supply: Vec<Supply>,
    /// TiH owed now that is not dated to a later epoch.
    pub carried_tih: f64,
    /// The seller's horizon: epochs sell what falls in `[now, now + it]`.
    pub horizon_hours: f64,
}

pub type PlanInputs = Arc<dyn Fn() -> PlanInput + Send + Sync>;

/// A seller's planned TH/s for future epoch `e` (hashrate planner); `None`
/// sizes that epoch from the measured rate and rentals.
pub type PlannedHashrate = Arc<dyn Fn(u64) -> Option<f64> + Send + Sync>;

/// Epoch `epoch`'s keyset sits at derivation index `index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub epoch: u64,
    pub index: u32,
}

/// TiH reserved in an epoch by a conversion melt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conversion {
    pub amount_tih: u64,
    pub epoch: u64,
    pub keyset_id: String,
    pub created_ms: u64,
    /// Signatures handed out, so a retry gets the same ones back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signatures: Option<Vec<BlindSignature>>,
    /// Blinded secrets (hex) the signatures are for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Persisted {
    #[serde(default)]
    anchor: Option<Anchor>,
    /// Epoch keysets cdk has rotated to: id → epoch.
    #[serde(default)]
    keysets: BTreeMap<String, u64>,
    /// Conversion melts by id (hex of the request hash).
    #[serde(default)]
    conversions: BTreeMap<String, Conversion>,
    /// Future epochs bought directly, by mint quote id.
    #[serde(default)]
    purchases: BTreeMap<String, Purchase>,
}

/// A future epoch bought directly over a payment rail: a mint quote whose
/// vouchers are signed with that epoch's key instead of the live keyset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Purchase {
    #[serde(flatten)]
    pub dated: Conversion,
    /// The quote's payment deadline (unix s); unpaid after it, the
    /// reservation is dropped.
    pub expiry_s: u64,
}

/// Target of a conversion melt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Current epoch if it has room, else the next one that has.
    Auto,
    Epoch(u64),
}

/// Request string of an `epoch` melt (JSON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConvertRequest {
    /// `"auto"` or an epoch number.
    pub epoch: serde_json::Value,
    pub amount_tih: u64,
    /// Makes two otherwise identical requests distinct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
}

impl ConvertRequest {
    pub fn parse(request: &str) -> Result<(Self, Target), Error> {
        let req: Self = serde_json::from_str(request)
            .map_err(|e| Error::Custom(format!("bad epoch request: {e}")))?;
        let target = match &req.epoch {
            serde_json::Value::String(s) if s == "auto" => Target::Auto,
            serde_json::Value::Number(n) => Target::Epoch(
                n.as_u64()
                    .ok_or_else(|| Error::Custom("epoch must be a whole number".into()))?,
            ),
            _ => return Err(Error::Custom("epoch must be \"auto\" or a number".into())),
        };
        if req.amount_tih == 0 {
            return Err(Error::Custom("amount_tih must be positive".into()));
        }
        Ok((req, target))
    }
}

/// Conversion id for a request string: hex of its SHA-256.
pub fn conversion_id(request: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(request.as_bytes()))
}

/// Whether `hours` can be [`Epochs::set_close_hours`]: 0 to one epoch.
pub fn check_close_hours(hours: f64) -> Result<(), String> {
    if !hours.is_finite() || !(0.0..=hashu_core::epoch::EPOCH_HOURS).contains(&hours) {
        return Err(format!(
            "the pause before an epoch ends must be 0 to {} hours",
            hashu_core::epoch::EPOCH_HOURS
        ));
    }
    Ok(())
}

/// The mint's epochs: clock, keysets and conversions.
pub struct Epochs {
    inner: Mutex<Persisted>,
    clock: Mutex<Option<EpochClock>>,
    inputs: Mutex<Option<PlanInputs>>,
    planned: Mutex<Option<PlannedHashrate>>,
    version: Mutex<KeySetVersion>,
    path: Option<PathBuf>,
    xpriv: Xpriv,
    amounts: Vec<u64>,
    /// Keysets already derived, by derivation index and version. Deriving
    /// one is a BIP-32 child and a point per amount, and the epoch routes
    /// ask for several per request: without this, `GET /v1/hashu/epochs`
    /// was the mine's most CPU-hungry read (see loadtest/RESULTS.md).
    derived: Mutex<HashMap<(u32, KeySetVersion), MintKeySet>>,
    /// Why future epochs don't sell now, if they don't: the ehash reserve
    /// holds every sale while it has a gap (#257).
    hold: Mutex<Option<String>>,
    /// Hours before the current epoch's expected end when its own vouchers
    /// stop selling, so no buyer gets less than this to redeem them. Later
    /// epochs keep selling. 0: sell to the end.
    close_hours: Mutex<f64>,
}

/// Most derived keysets [`Epochs`] keeps; past it the cache starts over.
/// Requests name epochs only from the anchor to the horizon, so this is
/// far more than a running mine needs.
const MAX_DERIVED: usize = 256;

impl std::fmt::Debug for Epochs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Epochs").finish_non_exhaustive()
    }
}

/// One signing context for every derivation: making one precomputes
/// tables, which costs more than the derivation it is used for.
fn secp() -> &'static bitcoin::secp256k1::Secp256k1<bitcoin::secp256k1::All> {
    static SECP: std::sync::OnceLock<bitcoin::secp256k1::Secp256k1<bitcoin::secp256k1::All>> =
        std::sync::OnceLock::new();
    SECP.get_or_init(bitcoin::secp256k1::Secp256k1::new)
}

fn derivation_path(unit: &CurrencyUnit, index: u32) -> DerivationPath {
    DerivationPath::from(vec![
        ChildNumber::from_hardened_idx(129372).expect("valid index"),
        ChildNumber::from_hardened_idx(unit.hashed_derivation_index()).expect("valid index"),
        ChildNumber::from_hardened_idx(index).expect("valid index"),
    ])
}

impl Epochs {
    /// Epochs for a mint built from `seed` signing `amounts`, kept in
    /// `path` (in memory with `None`).
    pub fn open(seed: &[u8], amounts: Vec<u64>, path: Option<PathBuf>) -> anyhow::Result<Self> {
        let p = match &path {
            Some(path) => match std::fs::read(path) {
                Ok(b) => serde_json::from_slice(&b)
                    .map_err(|e| anyhow::anyhow!("parse {}: {e}", path.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Persisted::default(),
                Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
            },
            None => Persisted::default(),
        };
        // cdk's signatory: `Xpriv::new_master(Bitcoin, seed)`.
        let xpriv = Xpriv::new_master(bitcoin::Network::Bitcoin, seed)
            .map_err(|e| anyhow::anyhow!("mint seed: {e}"))?;
        Ok(Self {
            inner: Mutex::new(p),
            clock: Mutex::new(None),
            inputs: Mutex::new(None),
            planned: Mutex::new(None),
            version: Mutex::new(KeySetVersion::Version01),
            path,
            xpriv,
            amounts,
            derived: Mutex::new(HashMap::new()),
            hold: Mutex::new(None),
            close_hours: Mutex::new(0.0),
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
            tracing::error!(path = %path.display(), error = %e, "could not save epochs");
        }
    }

    pub fn set_clock(&self, clock: EpochClock) {
        *self.clock.lock().unwrap() = Some(clock);
    }

    pub fn clock(&self) -> Option<EpochClock> {
        *self.clock.lock().unwrap()
    }

    pub fn set_plan_inputs(&self, f: PlanInputs) {
        *self.inputs.lock().unwrap() = Some(f);
    }

    /// Hook for a hashrate planner: future epochs with a planned rate are
    /// sized from it instead of the measured average. The current epoch
    /// always sells from what is measured.
    pub fn set_planned_hashrate(&self, f: PlannedHashrate) {
        *self.planned.lock().unwrap() = Some(f);
    }

    fn input(&self) -> Option<PlanInput> {
        let f = self.inputs.lock().unwrap().clone()?;
        Some(f())
    }

    /// The seller's horizon in hours.
    pub fn horizon_hours(&self) -> f64 {
        self.input()
            .map(|i| i.horizon_hours)
            .filter(|h| h.is_finite() && *h > 0.0)
            .unwrap_or(DEFAULT_HORIZON_HOURS)
    }

    /// Last epoch the horizon reaches: epochs up to it are listed (future
    /// ones as inactive keysets) and sold.
    pub fn last_epoch(&self) -> Option<u64> {
        let clock = self.clock()?;
        Some(
            hashu_core::epoch::last_epoch(&clock, self.horizon_hours())
                .min(clock.current() + MAX_EPOCHS_AHEAD),
        )
    }

    /// Future epochs the horizon reaches.
    pub fn future_epochs(&self) -> std::ops::RangeInclusive<u64> {
        match (self.clock(), self.last_epoch()) {
            (Some(c), Some(last)) => c.current() + 1..=last,
            #[allow(clippy::reversed_empty_ranges)]
            _ => 1..=0,
        }
    }

    pub fn anchor(&self) -> Option<Anchor> {
        self.inner.lock().unwrap().anchor
    }

    /// Keyset of epoch `epoch` derived from the seed (`None` before the
    /// anchor, i.e. before epochs were turned on).
    pub fn keyset_for(&self, epoch: u64) -> Option<MintKeySet> {
        let anchor = self.anchor()?;
        let index = anchor
            .index
            .checked_add(u32::try_from(epoch.checked_sub(anchor.epoch)?).ok()?)?;
        let version = *self.version.lock().unwrap();
        if let Some(k) = self.derived.lock().unwrap().get(&(index, version)) {
            return Some(k.clone());
        }
        let unit = tih_unit();
        let keyset = MintKeySet::generate_from_xpriv(
            secp(),
            self.xpriv,
            &self.amounts,
            unit.clone(),
            derivation_path(&unit, index),
            0,
            None,
            version,
        );
        let mut derived = self.derived.lock().unwrap();
        if derived.len() >= MAX_DERIVED {
            derived.clear();
        }
        derived.insert((index, version), keyset.clone());
        Some(keyset)
    }

    /// Public keys of epoch `epoch`'s keyset.
    pub fn keys_for(&self, epoch: u64) -> Option<KeySet> {
        self.keyset_for(epoch).map(|k| public_keyset(&k, None))
    }

    /// Epoch a keyset is dated to; `None` for a perpetual keyset (or one
    /// this mint does not know). Future epochs within the horizon are
    /// recognised too.
    pub fn epoch_of_keyset(&self, id: &str) -> Option<u64> {
        if let Some(e) = self.inner.lock().unwrap().keysets.get(id) {
            return Some(*e);
        }
        self.future_epochs()
            .find(|e| self.keyset_for(*e).is_some_and(|k| k.id.to_string() == id))
    }

    /// Epoch keysets cdk has rotated to: id → epoch.
    pub fn keysets(&self) -> BTreeMap<String, u64> {
        self.inner.lock().unwrap().keysets.clone()
    }

    /// Bring the mint's active TiH keyset up to the current epoch: on the
    /// first run, rotate once so vouchers already sold stay perpetual; then
    /// as soon as the chain enters each new epoch, whether or not
    /// redemptions are open (see the module docs). Returns the keysets
    /// rotated to.
    pub async fn sync(
        &self,
        mint: &cdk::Mint,
        db: &(dyn MintKeysDatabase<Err = cdk::cdk_database::Error> + Send + Sync),
    ) -> anyhow::Result<Vec<(u64, Id)>> {
        let Some(clock) = self.clock() else {
            return Ok(Vec::new());
        };
        let current = clock.current();
        let unit = tih_unit();
        let mut rotated = Vec::new();
        loop {
            // Keyset reads go through a transaction (cdk 0.18), which holds
            // the keyset lock, so the pointer and its info agree.
            let (active, info) = {
                let mut tx = db
                    .begin_transaction()
                    .await
                    .map_err(|e| anyhow::anyhow!("keyset read: {e}"))?;
                let read = async {
                    let active = *tx
                        .get_active_keysets()
                        .await
                        .map_err(|e| anyhow::anyhow!("active keyset: {e}"))?
                        .get(&unit)
                        .ok_or_else(|| anyhow::anyhow!("no active TiH keyset"))?;
                    let info = tx
                        .get_keyset_infos()
                        .await
                        .map_err(|e| anyhow::anyhow!("keyset info: {e}"))?
                        .into_iter()
                        .find(|k| k.id == active)
                        .ok_or_else(|| anyhow::anyhow!("no info for keyset {active}"))?;
                    anyhow::Ok((active, info))
                }
                .await;
                let _ = tx.rollback().await;
                read?
            };
            let index = info.derivation_path_index.unwrap_or(1);
            *self.version.lock().unwrap() = active.get_version();
            let want = {
                let mut g = self.inner.lock().unwrap();
                match g.anchor {
                    Some(a) => a.index as u64 + current.saturating_sub(a.epoch),
                    None => {
                        // First run: the active keyset holds perpetual
                        // vouchers; the current epoch gets the next index.
                        g.anchor = Some(Anchor {
                            epoch: current,
                            index: index + 1,
                        });
                        self.save(&g);
                        tracing::info!(epoch = current, index = index + 1, "epochs on");
                        index as u64 + 1
                    }
                }
            };
            if index as u64 >= want {
                if index as u64 > want {
                    tracing::error!(
                        index,
                        want,
                        "TiH keyset is ahead of the epoch schedule (rotated outside epochs?)"
                    );
                }
                let mut g = self.inner.lock().unwrap();
                let anchor = g.anchor.expect("set above");
                if index >= anchor.index {
                    let epoch = anchor.epoch + (index - anchor.index) as u64;
                    if g.keysets.insert(active.to_string(), epoch).is_none() {
                        self.save(&g);
                    }
                }
                return Ok(rotated);
            }
            let epoch = {
                let a = self.anchor().expect("set above");
                a.epoch + (index + 1 - a.index) as u64
            };
            let expected = self.keyset_for(epoch).map(|k| k.id);
            let new = mint
                .rotate_keyset(
                    unit.clone(),
                    self.amounts.clone(),
                    0,
                    active.get_version() == KeySetVersion::Version01,
                    None,
                )
                .await
                .map_err(|e| anyhow::anyhow!("rotate keyset: {e}"))?;
            if expected != Some(new.id) {
                tracing::error!(epoch, got = %new.id, expected = ?expected, "epoch keyset differs from the derived one");
            }
            tracing::info!(epoch, keyset = %new.id, "rotated TiH keyset to new epoch");
            {
                let mut g = self.inner.lock().unwrap();
                g.keysets.insert(new.id.to_string(), epoch);
                self.save(&g);
            }
            rotated.push((epoch, new.id));
        }
    }

    /// TiH reserved by conversions and future-epoch purchases in each epoch.
    pub fn dated(&self) -> BTreeMap<u64, u64> {
        let g = self.inner.lock().unwrap();
        let mut m = BTreeMap::new();
        for c in g
            .conversions
            .values()
            .chain(g.purchases.values().map(|p| &p.dated))
        {
            *m.entry(c.epoch).or_insert(0) += c.amount_tih;
        }
        m
    }

    /// Whether future epoch `epoch` can take `amount_tih` more.
    pub fn reserve_check(&self, epoch: u64, amount_tih: u64) -> Result<(), String> {
        let current = self
            .clock()
            .ok_or("the epoch clock has not read the chain yet")?
            .current();
        if epoch <= current {
            return Err(format!(
                "epoch {epoch} is not in the future; buy the current epoch at /v1/mint/quote"
            ));
        }
        if let Some(why) = self.hold.lock().unwrap().clone() {
            return Err(why);
        }
        self.resolve(Target::Epoch(epoch), amount_tih).map(|_| ())
    }

    /// Reserve `amount_tih` of future epoch `epoch` for mint quote
    /// `quote_id`. Only epochs after the current one, within the horizon:
    /// the current epoch sells through the live stock.
    pub fn reserve_purchase(
        &self,
        quote_id: &str,
        epoch: u64,
        amount_tih: u64,
        expiry_s: u64,
    ) -> Result<Purchase, String> {
        self.reserve_check(epoch, amount_tih)?;
        let keyset = self
            .keyset_for(epoch)
            .ok_or("epochs are not anchored yet")?;
        let p = Purchase {
            dated: Conversion {
                amount_tih,
                epoch,
                keyset_id: keyset.id.to_string(),
                created_ms: now_ms(),
                signatures: None,
                outputs: Vec::new(),
            },
            expiry_s,
        };
        let mut g = self.inner.lock().unwrap();
        g.purchases.insert(quote_id.to_string(), p.clone());
        self.save(&g);
        Ok(p)
    }

    pub fn purchase(&self, quote_id: &str) -> Option<Purchase> {
        self.inner.lock().unwrap().purchases.get(quote_id).cloned()
    }

    pub fn purchases(&self) -> BTreeMap<String, Purchase> {
        self.inner.lock().unwrap().purchases.clone()
    }

    /// Drop a reservation (its quote expired unpaid).
    pub fn drop_purchase(&self, quote_id: &str) {
        let mut g = self.inner.lock().unwrap();
        if g.purchases.remove(quote_id).is_some() {
            self.save(&g);
        }
    }

    /// Sign a purchase's outputs with its epoch's key. `issued`: the quote
    /// is already marked issued, so only the outputs signed before get
    /// their signatures again; otherwise new outputs replace an earlier
    /// attempt whose issuance never went through.
    pub fn sign_purchase(
        &self,
        quote_id: &str,
        outputs: &[BlindedMessage],
        issued: bool,
    ) -> Result<Vec<BlindSignature>, String> {
        let p = self.purchase(quote_id).ok_or("unknown purchase")?;
        let secrets: Vec<String> = outputs.iter().map(|o| o.blinded_secret.to_hex()).collect();
        if let Some(sigs) = &p.dated.signatures {
            if p.dated.outputs == secrets {
                return Ok(sigs.clone());
            }
            if issued {
                return Err("this quote is already issued for other outputs".into());
            }
        } else if issued {
            return Err("this quote is already issued".into());
        }
        let sigs = self.sign_outputs(&p.dated, outputs)?;
        let mut g = self.inner.lock().unwrap();
        let entry = g.purchases.get_mut(quote_id).ok_or("unknown purchase")?;
        entry.dated.signatures = Some(sigs.clone());
        entry.dated.outputs = secrets;
        self.save(&g);
        Ok(sigs)
    }

    /// TiH signed here rather than by cdk for epochs up to `through`
    /// (keysets cdk now knows): owed on top of what cdk counts.
    pub fn signed_outside_cdk(&self, through: u64) -> u64 {
        self.dated().range(..=through).map(|(_, v)| *v).sum()
    }

    /// Hold future-epoch sales with `Some(reason)`, or sell again.
    pub fn set_sales_hold(&self, reason: Option<String>) {
        *self.hold.lock().unwrap() = reason;
    }

    /// Stop selling the current epoch `hours` before its expected end (0:
    /// never). At most one epoch.
    pub fn set_close_hours(&self, hours: f64) -> Result<(), String> {
        check_close_hours(hours)?;
        *self.close_hours.lock().unwrap() = hours;
        Ok(())
    }

    pub fn close_hours(&self) -> f64 {
        *self.close_hours.lock().unwrap()
    }

    /// Unix seconds (estimated, from blocks left) when the current epoch's
    /// sales close, with `now_s` now; `None` without a pause or a clock.
    pub fn current_sales_close_at(&self, now_s: u64) -> Option<u64> {
        let h = self.close_hours();
        let clock = self.clock()?;
        (h > 0.0).then(|| {
            let ends = now_s + clock.blocks_left() * hashu_core::epoch::TARGET_BLOCK_SECS;
            ends.saturating_sub((h * 3600.0).round() as u64)
        })
    }

    /// Why the current epoch's vouchers don't sell now, if they don't: its
    /// last [`Self::close_hours`] have begun.
    pub fn current_sales_closed(&self) -> Option<String> {
        let h = self.close_hours();
        let clock = self.clock()?;
        if h <= 0.0 || clock.hours_left() > h {
            return None;
        }
        let n = clock.current();
        Some(format!(
            "epoch {n} ends in about {:.0} h, too soon to redeem; buy epoch {}",
            clock.hours_left().ceil(),
            n + 1
        ))
    }

    /// The plan for every epoch the horizon reaches.
    pub fn plan(&self) -> Option<Vec<PlanRow>> {
        self.plan_with(0.0)
    }

    /// [`Self::plan`] with `extra_tih` more owed now (work the inputs
    /// don't count, such as sealed epochs waiting their turn).
    pub fn plan_with(&self, extra_tih: f64) -> Option<Vec<PlanRow>> {
        let clock = self.clock()?;
        let mut input = self.input()?;
        input.carried_tih += extra_tih.max(0.0);
        let horizon = self.horizon_hours();
        let planned = self.planned.lock().unwrap().clone();
        let dated = self.dated();
        let mut rows = plan(
            &clock,
            &input.supply,
            input.carried_tih,
            |e| dated.get(&e).copied().unwrap_or(0) as f64,
            |e| planned.as_ref().and_then(|f| f(e)),
            horizon,
        );
        rows.truncate(MAX_EPOCHS_AHEAD as usize + 1);
        Some(rows)
    }

    /// Where `amount_tih` would go for `target`, or why it can't.
    pub fn resolve(&self, target: Target, amount_tih: u64) -> Result<u64, String> {
        let clock = self
            .clock()
            .ok_or("the epoch clock has not read the chain yet")?;
        let current = clock.current();
        match target {
            Target::Auto => {
                let rows = self.plan().ok_or("capacity not counted yet")?;
                next_available(&rows).ok_or_else(|| {
                    "no epoch has capacity; the vouchers stay valid as they are".into()
                })
            }
            Target::Epoch(e) if e < current => Err(format!("epoch {e} has ended")),
            Target::Epoch(e) if e > self.last_epoch().unwrap_or(current) => Err(format!(
                "epoch {e} is beyond the horizon (up to {})",
                self.last_epoch().unwrap_or(current)
            )),
            Target::Epoch(e) => {
                let rows = self.plan().ok_or("capacity not counted yet")?;
                let row = rows
                    .iter()
                    .find(|r| r.epoch == e)
                    .ok_or("epoch not in plan")?;
                let room = if e == current {
                    // The current epoch's own and expired vouchers are
                    // already counted in it.
                    row.capacity_tih > 0.0 && row.owed_tih <= row.capacity_tih
                } else {
                    row.free_tih >= amount_tih as f64
                };
                if room {
                    Ok(e)
                } else {
                    Err(format!(
                        "epoch {e} has room for {} TiH",
                        row.free_tih.floor() as u64
                    ))
                }
            }
        }
    }

    /// Reserve a conversion (idempotent by id).
    pub fn record(&self, id: &str, target: Target, amount_tih: u64) -> Result<Conversion, String> {
        if let Some(c) = self.conversion(id) {
            return Ok(c);
        }
        let epoch = self.resolve(target, amount_tih)?;
        let keyset = self
            .keyset_for(epoch)
            .ok_or("epochs are not anchored yet")?;
        let c = Conversion {
            amount_tih,
            epoch,
            keyset_id: keyset.id.to_string(),
            created_ms: now_ms(),
            signatures: None,
            outputs: Vec::new(),
        };
        let mut g = self.inner.lock().unwrap();
        let c = g.conversions.entry(id.to_string()).or_insert(c).clone();
        self.save(&g);
        Ok(c)
    }

    pub fn conversion(&self, id: &str) -> Option<Conversion> {
        self.inner.lock().unwrap().conversions.get(id).cloned()
    }

    /// Sign a conversion's outputs with its epoch's key. They must name
    /// that keyset and add up to the converted TiH. Signs once: the same
    /// outputs get the same signatures again, others are refused.
    pub fn sign(
        &self,
        id: &str,
        outputs: &[BlindedMessage],
    ) -> Result<Vec<BlindSignature>, String> {
        let c = self.conversion(id).ok_or("unknown conversion")?;
        let secrets: Vec<String> = outputs.iter().map(|o| o.blinded_secret.to_hex()).collect();
        if let Some(sigs) = &c.signatures {
            return if c.outputs == secrets {
                Ok(sigs.clone())
            } else {
                Err("this conversion is already signed for other outputs".into())
            };
        }
        let sigs = self.sign_outputs(&c, outputs)?;
        let mut g = self.inner.lock().unwrap();
        let entry = g.conversions.get_mut(id).ok_or("unknown conversion")?;
        if let Some(sigs) = &entry.signatures {
            // Raced with another call: answer as above.
            return if entry.outputs == secrets {
                Ok(sigs.clone())
            } else {
                Err("this conversion is already signed for other outputs".into())
            };
        }
        entry.signatures = Some(sigs.clone());
        entry.outputs = secrets;
        self.save(&g);
        Ok(sigs)
    }

    /// Blind-sign `outputs` for dated TiH `c` with its epoch's key: they
    /// must name that keyset, be distinct and add up to `c`'s amount.
    fn sign_outputs(
        &self,
        c: &Conversion,
        outputs: &[BlindedMessage],
    ) -> Result<Vec<BlindSignature>, String> {
        let secrets: Vec<String> = outputs.iter().map(|o| o.blinded_secret.to_hex()).collect();
        let total: u64 = outputs.iter().map(|o| u64::from(o.amount)).sum();
        if total != c.amount_tih {
            return Err(format!(
                "outputs add up to {total} TiH; the conversion is {} TiH",
                c.amount_tih
            ));
        }
        let mut seen = std::collections::HashSet::new();
        if !secrets.iter().all(|s| seen.insert(s)) {
            return Err("duplicate outputs".into());
        }
        let keyset = self
            .keyset_for(c.epoch)
            .ok_or("epochs are not anchored yet")?;
        if keyset.id.to_string() != c.keyset_id {
            return Err("epoch keyset changed; contact the operator".into());
        }
        if outputs.iter().any(|o| o.keyset_id != keyset.id) {
            return Err(format!(
                "outputs must use epoch {}'s keyset {}",
                c.epoch, keyset.id
            ));
        }
        blind_sign(&keyset, outputs)
    }

    /// The future epoch whose keyset every input and every output of a
    /// swap names, if there is one: a swap that stays inside one epoch
    /// that hasn't started, which the mint signs itself ([`Self::swap_future`]).
    pub fn future_swap_epoch(&self, inputs: &[Id], outputs: &[Id]) -> Option<u64> {
        let first = inputs.first()?;
        if !inputs.iter().chain(outputs).all(|id| id == first) || outputs.is_empty() {
            return None;
        }
        if self
            .inner
            .lock()
            .unwrap()
            .keysets
            .contains_key(&first.to_string())
        {
            return None;
        }
        self.future_epochs()
            .find(|e| self.keyset_for(*e).is_some_and(|k| k.id == *first))
    }

    /// Check and sign a swap inside future epoch `epoch` (see
    /// [`Self::future_swap_epoch`]): every input carries a valid signature
    /// of that epoch's key and meets its spending conditions (NUT-10/11/14,
    /// SIG_ALL included), inputs and outputs are distinct and balance, and
    /// every output names the same keyset. Says nothing about whether the
    /// inputs are spent: the caller records them in cdk's database, which
    /// refuses a proof it has seen, before handing the signatures out.
    pub fn swap_future(
        &self,
        epoch: u64,
        request: &SwapRequest,
    ) -> Result<Vec<BlindSignature>, String> {
        let keyset = self
            .keyset_for(epoch)
            .ok_or("epochs are not anchored yet")?;
        let inputs = request.inputs();
        let outputs = request.outputs();
        if inputs.is_empty() || outputs.is_empty() {
            return Err("a swap needs inputs and outputs".into());
        }
        if let Some(p) = inputs.iter().find(|p| p.keyset_id != keyset.id) {
            return Err(format!(
                "input from keyset {} in a swap inside epoch {epoch}",
                p.keyset_id
            ));
        }
        if let Some(o) = outputs.iter().find(|o| o.keyset_id != keyset.id) {
            return Err(format!(
                "outputs must use epoch {epoch}'s keyset {}, not {}",
                keyset.id, o.keyset_id
            ));
        }
        let mut seen = std::collections::HashSet::new();
        if !inputs.iter().all(|p| seen.insert(p.secret.to_string())) {
            return Err("duplicate inputs".into());
        }
        let mut seen = std::collections::HashSet::new();
        if !outputs.iter().all(|o| seen.insert(o.blinded_secret)) {
            return Err("duplicate outputs".into());
        }
        let total_in: u64 = inputs.iter().map(|p| u64::from(p.amount)).sum();
        let total_out: u64 = outputs.iter().map(|o| u64::from(o.amount)).sum();
        let fee = (inputs.len() as u64 * keyset.input_fee_ppk).div_ceil(1000);
        if total_in != total_out + fee {
            return Err(format!(
                "inputs ({total_in} TiH) and outputs ({total_out} TiH) don't balance"
            ));
        }
        for p in inputs {
            let pair = keyset
                .keys
                .get(&p.amount)
                .ok_or_else(|| format!("no key for amount {}", p.amount))?;
            cdk::dhke::verify_message(&pair.secret_key, p.c, p.secret.as_bytes())
                .map_err(|_| "a voucher's signature is not valid".to_string())?;
        }
        request
            .verify_spending_conditions()
            .map_err(|e| format!("spending conditions not met: {e}"))?;
        blind_sign(&keyset, outputs)
    }
}

/// The mint's signatory, which also signs a redemption's change on the
/// keyset of the epoch the redemption started in, after the mint rotated
/// past it (see the module docs). Everything else goes to `inner`
/// unchanged.
pub struct EpochSignatory {
    inner: Arc<dyn Signatory + Send + Sync>,
    epochs: Arc<Epochs>,
}

impl EpochSignatory {
    pub fn new(inner: Arc<dyn Signatory + Send + Sync>, epochs: Arc<Epochs>) -> Self {
        Self { inner, epochs }
    }

    /// The derived keyset of a past epoch `id` names, if `id` is an epoch
    /// keyset the mint has rotated past.
    async fn past_epoch_keyset(&self, id: &Id) -> Option<MintKeySet> {
        let epoch = *self.epochs.keysets().get(&id.to_string())?;
        let active = self
            .inner
            .keysets()
            .await
            .ok()?
            .keysets
            .iter()
            .any(|k| k.id == *id && k.active);
        if active {
            return None;
        }
        self.epochs.keyset_for(epoch).filter(|k| k.id == *id)
    }
}

#[async_trait]
impl Signatory for EpochSignatory {
    fn name(&self) -> String {
        self.inner.name()
    }

    async fn blind_sign(
        &self,
        blinded_messages: Vec<BlindedMessage>,
    ) -> Result<Vec<BlindSignature>, cdk::Error> {
        match self.inner.blind_sign(blinded_messages.clone()).await {
            Err(cdk::Error::InactiveKeyset) => {}
            other => return other,
        }
        // Some output names an inactive keyset: sign past epochs' outputs
        // here, in order, and leave the rest to cdk (which refuses any
        // other inactive keyset as before).
        let mut sigs = Vec::with_capacity(blinded_messages.len());
        for m in blinded_messages {
            match self.past_epoch_keyset(&m.keyset_id).await {
                Some(keyset) => {
                    let sig = blind_sign(&keyset, std::slice::from_ref(&m))
                        .map_err(cdk::Error::Custom)?;
                    tracing::info!(
                        keyset = %m.keyset_id,
                        amount = %m.amount,
                        "signed redemption change on a past epoch's keyset"
                    );
                    sigs.extend(sig);
                }
                None => sigs.extend(self.inner.blind_sign(vec![m]).await?),
            }
        }
        Ok(sigs)
    }

    async fn verify_proofs(&self, proofs: Vec<cdk::nuts::Proof>) -> Result<(), cdk::Error> {
        self.inner.verify_proofs(proofs).await
    }

    async fn keysets(&self) -> Result<SignatoryKeysets, cdk::Error> {
        self.inner.keysets().await
    }

    async fn subscribe_keysets(
        &self,
    ) -> Result<tokio::sync::watch::Receiver<SignatoryKeysets>, cdk::Error> {
        self.inner.subscribe_keysets().await
    }

    async fn rotate_keyset(&self, args: RotateKeyArguments) -> Result<SignatoryKeySet, cdk::Error> {
        self.inner.rotate_keyset(args).await
    }
}

/// Build `builder`'s mint from `seed` with an [`EpochSignatory`]: what
/// `MintBuilder::build_with_seed` does, plus the wrapper. `units` are the
/// units configured on the builder (fee, amounts), as cdk's signatory
/// reactivates their keysets at boot.
pub async fn build_mint(
    builder: cdk::mint::MintBuilder,
    keystore: Arc<dyn MintKeysDatabase<Err = cdk::cdk_database::Error> + Send + Sync>,
    seed: &[u8],
    units: std::collections::HashMap<CurrencyUnit, (u64, Vec<u64>)>,
    epochs: Arc<Epochs>,
) -> Result<cdk::Mint, cdk::Error> {
    let db = Arc::new(
        cdk_signatory::db_signatory::DbSignatory::new(keystore, seed, units, Default::default())
            .await?,
    );
    let inner = Arc::new(cdk_signatory::embedded::Service::new(db));
    builder
        .build_with_signatory(Arc::new(EpochSignatory::new(inner, epochs)))
        .await
}

/// Blind-sign `outputs` with `keyset`'s keys.
fn blind_sign(
    keyset: &MintKeySet,
    outputs: &[BlindedMessage],
) -> Result<Vec<BlindSignature>, String> {
    let mut sigs = Vec::with_capacity(outputs.len());
    for o in outputs {
        let pair = keyset
            .keys
            .get(&o.amount)
            .ok_or_else(|| format!("no key for amount {}", o.amount))?;
        let c_ = cdk::dhke::sign_message(&pair.secret_key, &o.blinded_secret)
            .map_err(|e| e.to_string())?;
        sigs.push(
            BlindSignature::new(o.amount, c_, keyset.id, &o.blinded_secret, &pair.secret_key)
                .map_err(|e| e.to_string())?,
        );
    }
    Ok(sigs)
}

/// The public half of a keyset, as `/v1/keys` serves it.
pub fn public_keyset(k: &MintKeySet, active: Option<bool>) -> KeySet {
    KeySet {
        id: k.id,
        unit: k.unit.clone(),
        active,
        keys: k.keys.clone().into(),
        input_fee_ppk: k.input_fee_ppk,
        final_expiry: k.final_expiry,
    }
}

/// Melt backend for method [`METHOD`]: spends vouchers into a conversion.
#[derive(Debug, Clone)]
pub struct EpochConverter {
    epochs: Arc<Epochs>,
}

impl EpochConverter {
    pub fn new(epochs: Arc<Epochs>) -> Self {
        Self { epochs }
    }

    fn request(unit: &CurrencyUnit, options: OutgoingPaymentOptions) -> Result<String, Error> {
        if *unit != tih_unit() {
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
}

fn lookup(id: &str) -> PaymentIdentifier {
    PaymentIdentifier::CustomId(id.to_string())
}

#[async_trait]
impl MintPayment for EpochConverter {
    type Err = Error;

    async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
        let mut custom = std::collections::HashMap::new();
        custom.insert(
            METHOD.to_string(),
            serde_json::json!({ "max_epochs_ahead": MAX_EPOCHS_AHEAD }).to_string(),
        );
        Ok(SettingsResponse {
            unit: tih_unit().to_string(),
            bolt11: None,
            bolt12: None,
            onchain: None,
            custom,
        })
    }

    async fn create_incoming_payment_request(
        &self,
        _options: IncomingPaymentOptions,
    ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
        Err(Error::UnsupportedPaymentOption)
    }

    async fn get_payment_quote(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<PaymentQuoteResponse, Self::Err> {
        let request = Self::request(unit, options)?;
        let (req, target) = ConvertRequest::parse(&request)?;
        // Refuse early when there is nowhere to go; checked again on melt.
        self.epochs
            .resolve(target, req.amount_tih)
            .map_err(Error::Custom)?;
        Ok(PaymentQuoteResponse {
            request_lookup_id: Some(lookup(&conversion_id(&request))),
            amount: Amount::new(req.amount_tih, unit.clone()),
            fee: Amount::new(0, unit.clone()),
            state: MeltQuoteState::Unpaid,
            extra_json: None,
            estimated_blocks: None,
            fee_options: None,
        })
    }

    async fn make_payment(
        &self,
        unit: &CurrencyUnit,
        options: OutgoingPaymentOptions,
    ) -> Result<MakePaymentResponse, Self::Err> {
        let request = Self::request(unit, options)?;
        let (req, target) = ConvertRequest::parse(&request)?;
        let id = conversion_id(&request);
        let c = self
            .epochs
            .record(&id, target, req.amount_tih)
            .map_err(Error::Custom)?;
        tracing::info!(conversion = %id, epoch = c.epoch, amount_tih = c.amount_tih, "vouchers converted");
        Ok(MakePaymentResponse {
            payment_lookup_id: lookup(&id),
            payment_proof: None,
            status: MeltQuoteState::Paid,
            total_spent: Amount::new(c.amount_tih, unit.clone()),
        })
    }

    async fn wait_payment_event(&self) -> Result<BoxStream<'static, Event>, Self::Err> {
        // Must stay open: see `HashrateMelter::wait_payment_event`.
        Ok(Box::pin(stream::pending()))
    }

    fn is_payment_event_stream_active(&self) -> bool {
        false
    }

    fn cancel_payment_event_stream(&self) {}

    async fn check_incoming_payment_status(
        &self,
        _payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
        Ok(Vec::new())
    }

    async fn check_outgoing_payment(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<MakePaymentResponse, Self::Err> {
        let PaymentIdentifier::CustomId(id) = payment_identifier else {
            return Err(Error::Custom("epoch expects a custom lookup id".into()));
        };
        let (status, amount) = match self.epochs.conversion(id) {
            Some(c) => (MeltQuoteState::Paid, c.amount_tih),
            None => (MeltQuoteState::Unpaid, 0),
        };
        Ok(MakePaymentResponse {
            payment_lookup_id: payment_identifier.clone(),
            payment_proof: None,
            status,
            total_spent: Amount::new(amount, tih_unit()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn epochs() -> Epochs {
        let e = Epochs::open(&[7u8; 32], (0..41).map(|i| 1u64 << i).collect(), None).unwrap();
        e.inner.lock().unwrap().anchor = Some(Anchor {
            epoch: 10,
            index: 2,
        });
        // 1,008 blocks left in epoch 10.
        e.set_clock(EpochClock::new(10 * 2016 + 1007));
        e.set_plan_inputs(Arc::new(|| PlanInput {
            supply: vec![Supply {
                ths: 1.0,
                hours_left: None,
            }],
            carried_tih: 0.0,
            horizon_hours: 168.0 + 3.0 * 336.0,
        }));
        e
    }

    #[tokio::test]
    async fn the_converter_quotes_records_and_refuses_what_it_cant_take() {
        use cdk::cdk_payment::{Bolt11IncomingPaymentOptions, CustomOutgoingPaymentOptions};
        let conv = EpochConverter::new(Arc::new(epochs()));
        let custom = |method: &str, request: &str| {
            OutgoingPaymentOptions::Custom(Box::new(CustomOutgoingPaymentOptions {
                method: method.into(),
                request: request.into(),
                amount: None,
                max_fee_amount: None,
                timeout_secs: None,
                melt_options: None,
                extra_json: None,
                quote_id: cdk::mint::QuoteId::new(),
            }))
        };
        let req = r#"{"epoch":"auto","amount_tih":5,"nonce":"n"}"#;
        let unit = tih_unit();
        let q = conv
            .get_payment_quote(&unit, custom(METHOD, req))
            .await
            .unwrap();
        assert_eq!(q.amount, Amount::new(5, unit.clone()));
        // Not before it's paid.
        let id = q.request_lookup_id.clone().unwrap();
        let st = conv.check_outgoing_payment(&id).await.unwrap();
        assert_eq!(st.status, MeltQuoteState::Unpaid);
        let paid = conv.make_payment(&unit, custom(METHOD, req)).await.unwrap();
        assert_eq!(paid.status, MeltQuoteState::Paid);
        let st = conv.check_outgoing_payment(&id).await.unwrap();
        assert_eq!(st.status, MeltQuoteState::Paid);
        assert!(conv
            .check_outgoing_payment(&PaymentIdentifier::PaymentHash([0; 32]))
            .await
            .is_err());

        // Wrong unit, method or options; it never takes incoming payments.
        assert!(conv
            .get_payment_quote(&CurrencyUnit::Sat, custom(METHOD, req))
            .await
            .is_err());
        assert!(conv
            .get_payment_quote(&unit, custom("bolt11", req))
            .await
            .is_err());
        assert!(conv
            .make_payment(&unit, custom(METHOD, "not json"))
            .await
            .is_err());
        assert!(conv
            .create_incoming_payment_request(IncomingPaymentOptions::Bolt11(
                Bolt11IncomingPaymentOptions {
                    description: None,
                    amount: Amount::new(1, CurrencyUnit::Sat),
                    unix_expiry: None,
                }
            ))
            .await
            .is_err());
        assert!(!conv.is_payment_event_stream_active());
        conv.cancel_payment_event_stream();
        assert!(conv
            .check_incoming_payment_status(&id)
            .await
            .unwrap()
            .is_empty());
        let _events = conv.wait_payment_event().await.unwrap();
        assert!(format!("{:?}", conv.epochs).contains("Epochs"));
    }

    #[test]
    fn a_damaged_epochs_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("epochs.json");
        std::fs::write(&path, "nope").unwrap();
        assert!(Epochs::open(&[7u8; 32], vec![1], Some(path)).is_err());
        assert!(Epochs::open(&[7u8; 32], vec![1], Some(dir.path().to_path_buf())).is_err());
    }

    #[test]
    fn parses_requests() {
        let (_, t) = ConvertRequest::parse(r#"{"epoch":"auto","amount_tih":5}"#).unwrap();
        assert_eq!(t, Target::Auto);
        let (r, t) = ConvertRequest::parse(r#"{"epoch":12,"amount_tih":5,"nonce":"a"}"#).unwrap();
        assert_eq!((t, r.amount_tih), (Target::Epoch(12), 5));
        assert!(ConvertRequest::parse(r#"{"epoch":"soon","amount_tih":5}"#).is_err());
        assert!(ConvertRequest::parse(r#"{"epoch":12,"amount_tih":0}"#).is_err());
        assert!(ConvertRequest::parse(r#"{"epoch":12,"amount_tih":1,"x":1}"#).is_err());
    }

    #[test]
    fn epoch_keysets_are_distinct_and_recognised() {
        let e = epochs();
        let k10 = e.keyset_for(10).unwrap().id;
        let k11 = e.keyset_for(11).unwrap().id;
        assert_ne!(k10, k11);
        assert_eq!(e.epoch_of_keyset(&k11.to_string()), Some(11));
        assert!(e.keyset_for(9).is_none());
    }

    /// Derived keysets are kept: asking again gives the same keys, a
    /// version change derives afresh, and a full cache starts over without
    /// changing any answer.
    #[test]
    fn derived_keysets_are_kept_and_match_a_fresh_derivation() {
        let e = epochs();
        let first = e.keyset_for(11).unwrap();
        assert_eq!(e.derived.lock().unwrap().len(), 1);
        assert_eq!(e.keyset_for(11).unwrap(), first);
        assert_eq!(e.derived.lock().unwrap().len(), 1);
        // A fresh Epochs from the same seed derives the same keyset.
        assert_eq!(epochs().keyset_for(11).unwrap(), first);

        *e.version.lock().unwrap() = KeySetVersion::Version00;
        let v0 = e.keyset_for(11).unwrap();
        assert_ne!(v0.id, first.id);
        assert_eq!(e.derived.lock().unwrap().len(), 2);
        *e.version.lock().unwrap() = KeySetVersion::Version01;

        // One amount keeps the many derivations below quick.
        let small = Epochs::open(&[7u8; 32], vec![1], None).unwrap();
        small.inner.lock().unwrap().anchor = Some(Anchor {
            epoch: 10,
            index: 2,
        });
        let k11 = small.keyset_for(11).unwrap();
        for epoch in 10..10 + MAX_DERIVED as u64 + 5 {
            small.keyset_for(epoch).unwrap();
        }
        assert!(small.derived.lock().unwrap().len() <= MAX_DERIVED);
        assert_eq!(small.keyset_for(11).unwrap(), k11);
        assert_eq!(e.keyset_for(11).unwrap(), first);
    }

    #[test]
    fn auto_goes_to_the_current_epoch_with_room() {
        let e = epochs();
        assert_eq!(e.resolve(Target::Auto, 4096), Ok(10));
        assert!(e.resolve(Target::Epoch(9), 1).is_err());
        assert!(e.resolve(Target::Epoch(14), 1).is_err());
        assert_eq!(e.resolve(Target::Epoch(12), 4096), Ok(12));
    }

    #[test]
    fn auto_rolls_to_the_next_epoch_when_the_current_is_full() {
        let e = epochs();
        let cap0 = hashu_core::denom::tih_from_ths_hours(1.0, 168.0);
        e.set_plan_inputs(Arc::new(move || PlanInput {
            supply: vec![Supply {
                ths: 1.0,
                hours_left: None,
            }],
            carried_tih: cap0 + 1.0,
            horizon_hours: 168.0 + 3.0 * 336.0,
        }));
        assert_eq!(e.resolve(Target::Auto, 4096), Ok(11));
        // The current epoch is oversold, so an explicit request for it fails.
        assert!(e.resolve(Target::Epoch(10), 1).is_err());
    }

    #[test]
    fn a_sales_hold_stops_future_epoch_sales_and_extra_owed_counts() {
        let e = epochs();
        assert!(e.reserve_check(11, 4096).is_ok());
        assert!(e.reserve_check(10, 1).is_err());
        e.set_sales_hold(Some("held for the reserve".into()));
        assert_eq!(
            e.reserve_check(11, 4096),
            Err("held for the reserve".into())
        );
        e.set_sales_hold(None);
        assert!(e.reserve_check(11, 4096).is_ok());
        let plain = e.plan().unwrap();
        let more = e.plan_with(1_000.0).unwrap();
        assert_eq!(more[0].owed_tih, plain[0].owed_tih + 1_000.0);
    }

    #[test]
    fn the_current_epoch_stops_selling_before_it_ends() {
        let e = epochs();
        // 30 blocks left: 5 h.
        e.set_clock(EpochClock::new(11 * 2016 - 31));
        assert_eq!(e.current_sales_closed(), None, "no pause set");
        assert_eq!(e.current_sales_close_at(1_000_000), None);
        e.set_close_hours(24.0).unwrap();
        let why = e.current_sales_closed().unwrap();
        assert!(
            why.contains("epoch 10") && why.contains("buy epoch 11"),
            "{why}"
        );
        assert_eq!(
            e.current_sales_close_at(1_000_000),
            Some(1_000_000 + 30 * 600 - 24 * 3600)
        );
        // A day and a bit left: still on sale.
        e.set_clock(EpochClock::new(11 * 2016 - 160));
        assert_eq!(e.current_sales_closed(), None);
        // Future epochs keep selling during the pause.
        e.set_clock(EpochClock::new(11 * 2016 - 31));
        assert!(e.reserve_check(11, 1).is_ok());
        e.set_close_hours(0.0).unwrap();
        assert_eq!(e.current_sales_closed(), None);
        assert!(e.set_close_hours(-1.0).is_err());
        assert!(e.set_close_hours(400.0).is_err());
        assert!(e.set_close_hours(f64::NAN).is_err());
    }

    #[test]
    fn future_epochs_fill_up() {
        let e = epochs();
        let cap = hashu_core::denom::tih_from_ths_hours(1.0, 336.0).floor() as u64;
        e.record("a", Target::Epoch(11), cap - 10).unwrap();
        assert!(e.resolve(Target::Epoch(11), 11).is_err());
        assert_eq!(e.resolve(Target::Epoch(11), 10), Ok(11));
        assert_eq!(e.signed_outside_cdk(10), 0);
        assert_eq!(e.signed_outside_cdk(11), cap - 10);
    }

    #[test]
    fn the_horizon_sets_which_epochs_are_on_sale() {
        let e = epochs();
        // 168 h left in epoch 10 and a 168 + 3 × 336 h horizon: 11-13.
        assert_eq!(e.future_epochs(), 11..=13);
        assert!(e.resolve(Target::Epoch(14), 1).is_err());
        // A two-week horizon reaches only half of epoch 11.
        e.set_plan_inputs(Arc::new(|| PlanInput {
            supply: vec![Supply {
                ths: 1.0,
                hours_left: None,
            }],
            carried_tih: 0.0,
            horizon_hours: 336.0,
        }));
        assert_eq!(e.future_epochs(), 11..=11);
        let half = hashu_core::denom::tih_from_ths_hours(1.0, 168.0).floor() as u64;
        assert_eq!(e.resolve(Target::Epoch(11), half), Ok(11));
        assert!(e.resolve(Target::Epoch(11), half + 2).is_err());
        assert!(e.resolve(Target::Epoch(12), 1).is_err());
        // A planned 4 TH/s for epoch 11 sizes it instead of the measured 1.
        e.set_planned_hashrate(Arc::new(|ep| (ep == 11).then_some(4.0)));
        assert_eq!(e.resolve(Target::Epoch(11), 3 * half), Ok(11));
    }

    #[test]
    fn signs_once_with_the_epoch_key() {
        use cdk::nuts::PreMintSecrets;
        let e = epochs();
        e.record("c", Target::Epoch(11), 5).unwrap();
        let ks = e.keyset_for(11).unwrap();
        let premint = PreMintSecrets::random(
            ks.id,
            Amount::from(5),
            &cdk::amount::SplitTarget::default(),
            &(0, (0..41).map(|i| 1u64 << i).collect::<Vec<_>>()).into(),
        )
        .unwrap();
        let outputs = premint.blinded_messages();
        let sigs = e.sign("c", &outputs).unwrap();
        assert_eq!(sigs.len(), outputs.len());
        // Unblind and check against the epoch's public keys.
        let keys = public_keyset(&ks, None);
        let proofs =
            cdk::dhke::construct_proofs(sigs.clone(), premint.rs(), premint.secrets(), &keys.keys)
                .unwrap();
        for p in &proofs {
            let k = ks.keys.get(&p.amount).unwrap();
            cdk::dhke::verify_message(&k.secret_key, p.c, p.secret.as_bytes()).unwrap();
        }
        // Same outputs: same signatures; others refused.
        assert_eq!(e.sign("c", &outputs).unwrap(), sigs);
        let other = PreMintSecrets::random(
            ks.id,
            Amount::from(5),
            &cdk::amount::SplitTarget::default(),
            &(0, vec![1, 2, 4]).into(),
        )
        .unwrap();
        assert!(e.sign("c", &other.blinded_messages()).is_err());
        // Wrong total or keyset.
        e.record("d", Target::Epoch(11), 6).unwrap();
        assert!(e.sign("d", &outputs).is_err());
    }

    #[tokio::test]
    async fn rotation_follows_the_derived_epoch_keysets() {
        use cdk::mint::{MintBuilder, UnitConfig};
        use cdk::nuts::PreMintSecrets;
        let amounts: Vec<u64> = (0..41).map(|i| 1u64 << i).collect();
        let seed = [9u8; 32];
        let mut b = MintBuilder::new(Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()));
        b.configure_unit(
            tih_unit(),
            UnitConfig {
                amounts: amounts.clone(),
                input_fee_ppk: 0,
            },
        )
        .unwrap();
        let keystore = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let mint = b.build_with_seed(keystore.clone(), &seed).await.unwrap();
        let active = |m: &cdk::Mint| {
            m.keysets()
                .keysets
                .into_iter()
                .find(|k| k.unit == tih_unit() && k.active)
                .unwrap()
                .id
        };
        let perpetual = active(&mint);

        let e = Epochs::open(&seed, amounts.clone(), None).unwrap();
        e.set_clock(EpochClock::new(10 * 2016 + 5));
        e.set_plan_inputs(Arc::new(|| PlanInput {
            supply: vec![Supply {
                ths: 1.0,
                hours_left: None,
            }],
            carried_tih: 0.0,
            horizon_hours: 168.0 + 3.0 * 336.0,
        }));
        let rotated = e.sync(&mint, keystore.as_ref()).await.unwrap();
        assert_eq!(rotated.len(), 1);
        assert_eq!(rotated[0].0, 10);
        let k10 = active(&mint);
        assert_ne!(k10, perpetual, "vouchers sold before epochs stay perpetual");
        assert_eq!(e.keyset_for(10).unwrap().id, k10);
        assert_eq!(e.epoch_of_keyset(&k10.to_string()), Some(10));
        assert_eq!(e.epoch_of_keyset(&perpetual.to_string()), None);
        // Nothing more to do within the epoch.
        assert!(e.sync(&mint, keystore.as_ref()).await.unwrap().is_empty());

        // Vouchers dated to epoch 12, signed ahead of time.
        e.record("fwd", Target::Epoch(12), 6).unwrap();
        let ks12 = e.keyset_for(12).unwrap();
        let premint = PreMintSecrets::random(
            ks12.id,
            Amount::from(6),
            &cdk::amount::SplitTarget::default(),
            &(0, amounts.clone()).into(),
        )
        .unwrap();
        let sigs = e.sign("fwd", &premint.blinded_messages()).unwrap();
        let proofs = cdk::dhke::construct_proofs(
            sigs,
            premint.rs(),
            premint.secrets(),
            &public_keyset(&ks12, None).keys,
        )
        .unwrap();
        // Not spendable before epoch 12.
        assert!(mint.verify_proofs(proofs.clone()).await.is_err());

        // Epoch 12 arrives: the mint rotates at once, through epoch 11.
        e.set_clock(EpochClock::new(12 * 2016));
        let rotated = e.sync(&mint, keystore.as_ref()).await.unwrap();
        assert_eq!(
            rotated.iter().map(|r| r.0).collect::<Vec<_>>(),
            vec![11, 12]
        );
        assert_eq!(active(&mint), ks12.id);
        mint.verify_proofs(proofs).await.unwrap();
    }

    /// A swap inside a future epoch: only that epoch's valid, distinct,
    /// balanced vouchers and outputs are signed.
    #[test]
    fn future_swaps_are_checked_before_signing() {
        use cdk::nuts::{PreMintSecrets, SwapRequest};
        let denoms: Vec<u64> = (0..41).map(|i| 1u64 << i).collect();
        let e = epochs();
        let ks = e.keyset_for(11).unwrap();
        let premint = |amount: u64, id: Id| {
            PreMintSecrets::random(
                id,
                Amount::from(amount),
                &cdk::amount::SplitTarget::default(),
                &(0, denoms.clone()).into(),
            )
            .unwrap()
        };
        // Vouchers of epoch 11 worth 4 (one proof), from a conversion.
        e.record("c", Target::Epoch(11), 4).unwrap();
        let pm = premint(4, ks.id);
        let sigs = e.sign("c", &pm.blinded_messages()).unwrap();
        let keys = public_keyset(&ks, None);
        let proofs = cdk::dhke::construct_proofs(sigs, pm.rs(), pm.secrets(), &keys.keys).unwrap();
        let out = premint(4, ks.id).blinded_messages();

        let swap = |inputs: Vec<cdk::nuts::Proof>, outputs: Vec<BlindedMessage>| {
            e.swap_future(11, &SwapRequest::new(inputs, outputs))
        };
        assert!(e
            .swap_future(99_999, &SwapRequest::new(proofs.clone(), out.clone()))
            .is_err());
        assert!(swap(vec![], out.clone())
            .unwrap_err()
            .contains("inputs and outputs"));
        let other = e.keyset_for(12).unwrap();
        let mut foreign = proofs.clone();
        foreign[0].keyset_id = other.id;
        assert!(swap(foreign, out.clone())
            .unwrap_err()
            .contains("input from keyset"));
        let wrong_out = premint(4, other.id).blinded_messages();
        assert!(swap(proofs.clone(), wrong_out)
            .unwrap_err()
            .contains("outputs must use"));
        let twice = [proofs.clone(), proofs.clone()].concat();
        assert!(swap(twice, out.clone())
            .unwrap_err()
            .contains("duplicate inputs"));
        let mut dup = premint(2, ks.id).blinded_messages();
        dup.push(dup[0].clone());
        assert!(swap(proofs.clone(), dup)
            .unwrap_err()
            .contains("duplicate outputs"));
        let short = premint(2, ks.id).blinded_messages();
        assert!(swap(proofs.clone(), short).is_err());
        let mut forged = proofs.clone();
        forged[0].c = out[0].blinded_secret;
        assert!(swap(forged, out.clone()).unwrap_err().contains("not valid"));
        assert_eq!(swap(proofs, out).unwrap().len(), 1);
    }

    /// The signatory signs change on a past epoch's keyset (what an open
    /// redemption's blanks name after the rotation), and leaves every
    /// other inactive keyset refused.
    #[tokio::test]
    async fn signatory_signs_change_on_past_epoch_keysets_only() {
        use cdk::mint::{MintBuilder, UnitConfig};
        use cdk::nuts::PreMintSecrets;
        let amounts: Vec<u64> = (0..41).map(|i| 1u64 << i).collect();
        let seed = [3u8; 32];
        let e = Arc::new(Epochs::open(&seed, amounts.clone(), None).unwrap());
        let mut b = MintBuilder::new(Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap()));
        b.configure_unit(
            tih_unit(),
            UnitConfig {
                amounts: amounts.clone(),
                input_fee_ppk: 0,
            },
        )
        .unwrap();
        let keystore = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let units = [(tih_unit(), (0, amounts.clone()))].into_iter().collect();
        let mint = build_mint(b, keystore.clone(), &seed, units, e.clone())
            .await
            .unwrap();
        let perpetual = mint
            .keysets()
            .keysets
            .into_iter()
            .find(|k| k.unit == tih_unit() && k.active)
            .unwrap()
            .id;
        e.set_clock(EpochClock::new(10 * 2016));
        e.sync(&mint, keystore.as_ref()).await.unwrap();
        let k10 = e.keyset_for(10).unwrap();
        let blanks = |id: Id| {
            PreMintSecrets::random(
                id,
                Amount::from(6),
                &cdk::amount::SplitTarget::default(),
                &(0, amounts.clone()).into(),
            )
            .unwrap()
        };
        // Blanks of epoch 10, sent while it was current.
        let change = blanks(k10.id);
        let active = mint.blind_sign(change.blinded_messages()).await.unwrap();
        assert!(active.iter().all(|s| s.keyset_id == k10.id));

        // Epoch 11 starts; the change is still signed on epoch 10's key,
        // as the wallet unblinds it with that keyset.
        e.set_clock(EpochClock::new(11 * 2016));
        assert_eq!(e.sync(&mint, keystore.as_ref()).await.unwrap().len(), 1);
        let late = blanks(k10.id);
        let sigs = mint.blind_sign(late.blinded_messages()).await.unwrap();
        assert!(sigs.iter().all(|s| s.keyset_id == k10.id));
        let proofs = cdk::dhke::construct_proofs(
            sigs,
            late.rs(),
            late.secrets(),
            &public_keyset(&k10, None).keys,
        )
        .unwrap();
        mint.verify_proofs(proofs).await.unwrap();

        // Mixed with the current epoch's outputs: each on its own keyset,
        // in order.
        let k11 = e.keyset_for(11).unwrap();
        let mut mixed = blanks(k11.id).blinded_messages();
        let n11 = mixed.len();
        mixed.extend(blanks(k10.id).blinded_messages());
        let sigs = mint.blind_sign(mixed.clone()).await.unwrap();
        assert_eq!(sigs.len(), mixed.len());
        assert!(sigs[..n11].iter().all(|s| s.keyset_id == k11.id));
        assert!(sigs[n11..].iter().all(|s| s.keyset_id == k10.id));

        // The perpetual keyset is inactive but no epoch's: still refused.
        assert!(matches!(
            mint.blind_sign(blanks(perpetual).blinded_messages()).await,
            Err(cdk::Error::InactiveKeyset)
        ));
        // A future epoch's keyset is unknown to cdk: refused as before.
        let k12 = e.keyset_for(12).unwrap();
        assert!(mint
            .blind_sign(blanks(k12.id).blinded_messages())
            .await
            .is_err());
        // cdk still refuses inactive outputs before signing on a swap.
        assert!(mint
            .verify_outputs(&blanks(k10.id).blinded_messages())
            .is_err());
    }
}
