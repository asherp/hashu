//! Ehash from pools the operator trusts, swapped for TiH (#227).
//!
//! An ehash pool (Hashpool, vnprc/hashpool) pays miners ehash: Cashu proofs
//! in one unit per daily epoch (`hash_<pool key>_<epoch id>`). The operator
//! picks the pools whose ehash the mine takes (operator API
//! `/api/ehash-mints`, saved with the other operator settings; none by
//! default). A wallet then posts ehash to `POST /checkout/api/ehash/swap`
//! and gets TiH back: one more way in, like Lightning or USDT. Hashu still
//! never pays sats out.
//!
//! - **Today's day only.** Ehash of a day the pool still mines
//!   (`settled_at` unset) swaps; an ended day's doesn't. Its pay is fixed
//!   by then, so taking it 1:1 by work would be a free option on hashprice
//!   (swap only if it rose). Ended days go to sats at the pool instead.
//! - **Rate: 1:1 by work, as the pool defines it at the time.** Each
//!   pool publishes `share_scale` per epoch at `GET /v1/ehash/epochs`; one
//!   ehash of an epoch with scale `s` is the work of a share at difficulty
//!   2^s, which is 2^(s−8) TiH ([`hashpool::tih_per_ehash`]). The scale is
//!   read from that pool for that unit on every swap, never assumed or
//!   carried across pools. Flat epochs (`share_scale` null: one ehash per
//!   share, no fixed work) and units the pool doesn't list are refused.
//! - **Same limits as a purchase.** Paused sales, the stock cap, the
//!   smallest purchase and the largest order apply as on every rail.
//! - **Nothing spent on a refusal.** The ehash is checked unspent at the
//!   pool before anything else, and the TiH quote is made before the ehash
//!   is taken. The mine then swaps the ehash at the pool for proofs of its
//!   own (planned first and saved, so a lost answer is restored, NUT-09),
//!   marks the quote paid (`ehash-…` payment id) and mints the TiH.
//! - **The mine keeps the ehash.** It goes into `ehash-inbox.json` in the
//!   data dir, per pool and unit, written whole and renamed into place on
//!   every change. It is the mine's to hold or convert at the pool later
//!   (its own payout); the operator sees it in `/api/ehash-mints`.
//!
//! One swap runs at a time, so the same ehash can't be taken twice.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware::from_fn;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Json;
use cdk::mint_url::MintUrl;
use cdk::nuts::{CurrencyUnit, Proofs, Token};
use hashu_mint::capacity::MIN_PURCHASE_TIH;
use hashu_mint::hashpool::{self, SplitPlan};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::checkout::{
    allow_any_origin, err, fresh_wallet, mint_marked_paid, new_quote, now_ms, preflight,
    CheckoutState,
};

/// Payment ids of quotes paid with ehash start with this.
pub const PAYMENT_PREFIX: &str = "ehash-";

/// Most swaps the file keeps a record of; the oldest go first.
pub const MAX_RECORDS: usize = 1000;

/// One swap, as the mine records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwapRecord {
    pub id: String,
    pub at_ms: u64,
    pub mint: String,
    pub unit: String,
    pub ehash: u64,
    pub share_scale: u32,
    pub tih: u64,
    /// The mine's TiH quote it paid.
    pub quote: String,
    /// False until the TiH are minted.
    #[serde(default)]
    pub issued: bool,
    /// The ehash went into the ehash reserve (#257): taken at a reserve
    /// pool while the reserve is on, it backs the TiH issued for it and
    /// is the holders', not the operator's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reserve: bool,
}

/// A swap sent to the pool whose answer hasn't come back yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSwap {
    pub record: SwapRecord,
    pub plan: SplitPlan,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct File {
    /// Ehash held, by pool URL, then unit.
    #[serde(default)]
    held: BTreeMap<String, BTreeMap<String, Proofs>>,
    /// Swaps whose pool answer was lost, by swap id.
    #[serde(default)]
    pending: BTreeMap<String, PendingSwap>,
    /// Past swaps, oldest first.
    #[serde(default)]
    swaps: Vec<SwapRecord>,
    /// What the operator did with held ehash, oldest first.
    #[serde(default)]
    actions: Vec<Action>,
    /// Conversions sent to the pool whose answer hasn't come back, by
    /// `"<mint> <unit>"`.
    #[serde(default)]
    converting: BTreeMap<String, Converting>,
}

/// A conversion of held ehash for msat, saved before it is sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Converting {
    pub ehash: u64,
    pub msat: u64,
    pub plan: SplitPlan,
}

/// Requests one conversion may send while the pool keeps answering that
/// the day's counters moved (another holder converted first).
pub const CONVERT_ATTEMPTS: usize = 4;

/// One operator action on held ehash (see [`EhashInbox::convert`],
/// [`EhashInbox::withdraw`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub at_ms: u64,
    pub mint: String,
    pub unit: String,
    /// `convert` (ehash swapped for msat at the pool) or `withdraw`
    /// (handed to the operator as a token).
    pub kind: String,
    pub ehash: u64,
    /// msat the pool paid, for a conversion.
    #[serde(default)]
    pub msat: Option<u64>,
    /// The token handed out, for a withdrawal (so it is never lost).
    #[serde(default)]
    pub token: Option<String>,
}

/// The ehash the mine holds, and its swaps.
#[derive(Debug)]
pub struct EhashInbox {
    path: Option<PathBuf>,
    file: Mutex<File>,
    /// Held for a whole swap: one at a time.
    turn: tokio::sync::Mutex<()>,
}

impl EhashInbox {
    /// Kept at `path` (read now if it exists), or in memory with `None`.
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let file = match &path {
            Some(p) => match std::fs::read(p) {
                Ok(b) => serde_json::from_slice(&b)
                    .map_err(|e| anyhow::anyhow!("parse {}: {e}", p.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => File::default(),
                Err(e) => return Err(anyhow::anyhow!("read {}: {e}", p.display())),
            },
            None => File::default(),
        };
        Ok(Self {
            path,
            file: Mutex::new(file),
            turn: tokio::sync::Mutex::new(()),
        })
    }

    /// In `<data_dir>/ehash-inbox.json`.
    pub fn in_data_dir(data_dir: &std::path::Path) -> anyhow::Result<Self> {
        Self::open(Some(data_dir.join("ehash-inbox.json")))
    }

    fn change<T>(&self, f: impl FnOnce(&mut File) -> T) -> Result<T, String> {
        let mut file = self.file.lock().unwrap();
        let mut next = file.clone();
        let out = f(&mut next);
        if let Some(path) = &self.path {
            let tmp = path.with_extension("json.tmp");
            serde_json::to_vec_pretty(&next)
                .map_err(std::io::Error::other)
                .and_then(|b| std::fs::write(&tmp, b))
                .and_then(|_| std::fs::rename(&tmp, path))
                .map_err(|e| format!("write {}: {e}", path.display()))?;
        }
        *file = next;
        Ok(out)
    }

    /// Ehash held at `mint`, by unit.
    pub fn held(&self, mint: &str) -> BTreeMap<String, u64> {
        let file = self.file.lock().unwrap();
        file.held
            .get(mint)
            .map(|units| {
                units
                    .iter()
                    .map(|(u, p)| (u.clone(), hashpool::total(p)))
                    .filter(|(_, a)| *a > 0)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The proofs held at `mint` in `unit` (to convert or export them).
    pub fn proofs(&self, mint: &str, unit: &str) -> Proofs {
        let file = self.file.lock().unwrap();
        file.held
            .get(mint)
            .and_then(|u| u.get(unit))
            .cloned()
            .unwrap_or_default()
    }

    /// Past swaps, oldest first.
    pub fn swaps(&self) -> Vec<SwapRecord> {
        self.file.lock().unwrap().swaps.clone()
    }

    /// Swaps still waiting for the pool's answer.
    pub fn pending(&self) -> Vec<PendingSwap> {
        self.file
            .lock()
            .unwrap()
            .pending
            .values()
            .cloned()
            .collect()
    }

    /// Hold `proofs`, already the mine's own (e.g. restored from a
    /// backup), as `unit` ehash from `mint`.
    pub fn hold(&self, mint: &str, unit: &str, proofs: Proofs) -> Result<(), String> {
        self.change(|f| {
            f.held
                .entry(mint.to_string())
                .or_default()
                .entry(unit.to_string())
                .or_default()
                .extend(proofs)
        })
    }

    /// The pools the mine holds ehash from.
    pub fn mints(&self) -> Vec<String> {
        self.file
            .lock()
            .unwrap()
            .held
            .iter()
            .filter(|(_, units)| units.values().any(|p| !p.is_empty()))
            .map(|(m, _)| m.clone())
            .collect()
    }

    /// Past operator actions, oldest first.
    pub fn actions(&self) -> Vec<Action> {
        self.file.lock().unwrap().actions.clone()
    }

    fn act(&self, a: Action, mint: &str, unit: &str) -> Result<(), String> {
        self.change(|f| {
            if let Some(units) = f.held.get_mut(mint) {
                units.remove(unit);
            }
            f.actions.push(a);
            if f.actions.len() > MAX_RECORDS {
                let extra = f.actions.len() - MAX_RECORDS;
                f.actions.drain(..extra);
            }
        })
    }

    /// Hand all of `unit`'s ehash at `mint` to the operator as a Cashu
    /// token, and stop holding it. The token is also kept in the action
    /// record.
    pub async fn withdraw(&self, mint: &str, unit: &str) -> Result<(String, u64), String> {
        let _turn = self.turn.lock().await;
        let proofs = self.proofs(mint, unit);
        if proofs.is_empty() {
            return Err(format!("the mine holds no {unit} from {mint}"));
        }
        let ehash = hashpool::total(&proofs);
        let token = hashpool::token(mint, unit, proofs)?;
        self.act(
            Action {
                at_ms: now_ms(),
                mint: mint.into(),
                unit: unit.into(),
                kind: "withdraw".into(),
                ehash,
                msat: None,
                token: Some(token.clone()),
            },
            mint,
            unit,
        )?;
        tracing::info!(mint, unit, ehash, "operator withdrew held ehash");
        Ok((token, ehash))
    }

    /// Conversions whose pool answer was lost (see [`Self::convert`]).
    pub fn converting(&self) -> BTreeMap<String, Converting> {
        self.file.lock().unwrap().converting.clone()
    }

    /// Swap all of a paid day's ehash at `mint` for msat at the pool's
    /// payout formula, kept in the mine's msat wallet there (`wallets`).
    /// The swap is saved before it is sent: if the pool's answer is lost,
    /// the ehash stays listed and the next call fetches it (NUT-09).
    /// Returns the ehash and the msat.
    pub async fn convert(
        &self,
        mint: &str,
        unit: &str,
        wallets: &crate::sat_mints::SatInbox,
    ) -> Result<(u64, u64), String> {
        let _turn = self.turn.lock().await;
        let client = hashpool::Client::new(mint);
        let key = format!("{mint} {unit}");
        let lost = |e: &str| {
            tracing::error!(mint, unit, error = %e, "ehash conversion sent; the pool's answer was lost");
            format!(
                "{mint} took the ehash but its answer was lost ({e}); convert again to fetch it"
            )
        };
        let saved = self.file.lock().unwrap().converting.get(&key).cloned();
        if let Some(c) = saved {
            match client.finish_split(&c.plan).await {
                Ok(mut parts) => {
                    let msat = parts.pop().unwrap_or_default();
                    return self.converted(mint, unit, c.ehash, msat, wallets).await;
                }
                Err(e) if client.all_unspent(&c.plan.inputs).await == Ok(true) => {
                    tracing::warn!(mint, unit, error = %e, "the pool never took a saved conversion; starting over");
                    self.change(|f| f.converting.remove(&key))?;
                }
                Err(e) => return Err(lost(&e)),
            }
        }
        let proofs = self.proofs(mint, unit);
        if proofs.is_empty() {
            return Err(format!("the mine holds no {unit} from {mint}"));
        }
        let mut day = client
            .epochs()
            .await?
            .into_iter()
            .find(|e| e.unit == unit)
            .ok_or_else(|| format!("{mint} doesn't list {unit} among its days"))?;
        if day.stage() != "paid" {
            return Err(format!("{mint} hasn't paid out {unit} yet"));
        }
        let keyset = client.keyset("msat").await?;
        let ehash = hashpool::total(&proofs);
        let mut last = String::new();
        for _ in 0..CONVERT_ATTEMPTS {
            let msat = hashpool::payout_msat(&day, ehash);
            if msat == 0 {
                return Err(format!("{mint} owes nothing more for {unit}"));
            }
            let plan = hashpool::plan_outputs(proofs.clone(), &keyset, msat)?;
            let c = Converting {
                ehash,
                msat,
                plan: plan.clone(),
            };
            self.change(|f| f.converting.insert(key.clone(), c))?;
            match client.finish_split(&plan).await {
                Ok(mut parts) => {
                    let msat = parts.pop().unwrap_or_default();
                    return self.converted(mint, unit, ehash, msat, wallets).await;
                }
                Err(e) => {
                    if let Some((spent, paid)) = hashpool::moved_counters(&e) {
                        // Refused, nothing taken: size it again.
                        day.spent_total = Some(spent);
                        day.paid_msat = Some(paid);
                        last = e;
                        continue;
                    }
                    if client.all_unspent(&proofs).await == Ok(true) {
                        self.change(|f| f.converting.remove(&key))?;
                        return Err(e);
                    }
                    return Err(lost(&e));
                }
            }
        }
        self.change(|f| f.converting.remove(&key))?;
        Err(last)
    }

    /// The pool paid `msat` for `unit`'s ehash: keep it, stop holding the
    /// ehash, record it.
    async fn converted(
        &self,
        mint: &str,
        unit: &str,
        ehash: u64,
        msat: Proofs,
        wallets: &crate::sat_mints::SatInbox,
    ) -> Result<(u64, u64), String> {
        let total = hashpool::total(&msat);
        // Never drop the msat: if the wallet won't keep them, the record
        // holds them as a token.
        let kept = wallets
            .keep(mint, CurrencyUnit::Msat, msat.clone())
            .await
            .map_err(|e| e.to_string());
        let token = match &kept {
            Ok(()) => None,
            Err(e) => {
                tracing::error!(mint, error = %e, "converted ehash, but the msat wallet refused them");
                hashpool::token(mint, "msat", msat).ok()
            }
        };
        let key = format!("{mint} {unit}");
        self.change(|f| f.converting.remove(&key))?;
        self.act(
            Action {
                at_ms: now_ms(),
                mint: mint.into(),
                unit: unit.into(),
                kind: "convert".into(),
                ehash,
                msat: Some(total),
                token,
            },
            mint,
            unit,
        )?;
        if let Err(e) = kept {
            return Err(format!(
                "converted to {total} msat, but the mine couldn't keep them ({e}); they are in the action record as a token"
            ));
        }
        tracing::info!(
            mint,
            unit,
            ehash,
            msat = total,
            "operator converted held ehash to msat"
        );
        Ok((ehash, total))
    }

    /// What the operator sees for `mint`: ehash held per unit, TiH issued
    /// for it, swaps waiting on the pool.
    pub fn summary(&self, mint: &str) -> Value {
        let file = self.file.lock().unwrap();
        let mine = |r: &&SwapRecord| r.mint == mint;
        let swaps: Vec<&SwapRecord> = file.swaps.iter().filter(mine).collect();
        let units: BTreeMap<String, u64> = file
            .held
            .get(mint)
            .map(|units| {
                units
                    .iter()
                    .map(|(u, p)| (u.clone(), hashpool::total(p)))
                    .filter(|(_, a)| *a > 0)
                    .collect()
            })
            .unwrap_or_default();
        json!({
            "units": units,
            "swaps": swaps.len(),
            "tih_issued": swaps.iter().filter(|r| r.issued).map(|r| r.tih).sum::<u64>(),
            "unissued": swaps.iter().filter(|r| !r.issued).map(|r| json!({
                "id": r.id, "quote": r.quote, "tih": r.tih,
            })).collect::<Vec<_>>(),
            "pending": file.pending.values().filter(|p| p.record.mint == mint).count(),
        })
    }

    /// Move swap `id`'s ehash (`proofs`, at `mint` in `unit`) out of the
    /// operator's holdings into the ehash reserve kept in `pots`. The
    /// reserve gets it first: should the second write fail, the same
    /// proofs are in both, never in neither.
    pub fn to_reserve(
        &self,
        id: &str,
        mint: &str,
        unit: &str,
        proofs: &Proofs,
        pots: &hashu_mint::expired_pot::Pots,
    ) -> Result<(), String> {
        pots.deposit_reserve(mint, unit, proofs.clone());
        let secrets: Vec<_> = proofs.iter().map(|p| p.secret.clone()).collect();
        self.change(|f| {
            if let Some(held) = f.held.get_mut(mint).and_then(|u| u.get_mut(unit)) {
                held.retain(|p| !secrets.contains(&p.secret));
            }
            if let Some(r) = f.swaps.iter_mut().find(|r| r.id == id) {
                r.reserve = true;
            }
        })
    }

    fn begin(&self, p: PendingSwap) -> Result<(), String> {
        self.change(|f| {
            f.pending.insert(p.record.id.clone(), p);
        })
    }

    /// The pool answered: keep the proofs, record the swap.
    fn landed(&self, id: &str, proofs: Proofs) -> Result<SwapRecord, String> {
        self.change(|f| {
            let p = f.pending.remove(id)?;
            f.held
                .entry(p.record.mint.clone())
                .or_default()
                .entry(p.record.unit.clone())
                .or_default()
                .extend(proofs);
            f.swaps.push(p.record.clone());
            if f.swaps.len() > MAX_RECORDS {
                let extra = f.swaps.len() - MAX_RECORDS;
                f.swaps.drain(..extra);
            }
            Some(p.record)
        })?
        .ok_or_else(|| format!("no pending swap {id}"))
    }

    /// The pool refused: nothing was taken, forget the swap.
    fn dropped(&self, id: &str) -> Result<(), String> {
        self.change(|f| {
            f.pending.remove(id);
        })
    }

    fn issued(&self, id: &str) -> Result<(), String> {
        self.change(|f| {
            if let Some(r) = f.swaps.iter_mut().find(|r| r.id == id) {
                r.issued = true;
            }
        })
    }

    /// Try again to finish swaps whose answer was lost (restore, NUT-09).
    /// Returns how many landed. Their TiH quotes stay unpaid: the operator
    /// sees them as unissued and can settle with the payer.
    pub async fn retry_pending(&self) -> usize {
        let _turn = self.turn.lock().await;
        let mut landed = 0;
        for p in self.pending() {
            let client = hashpool::Client::new(&p.record.mint);
            match client.finish_split(&p.plan).await {
                Ok(mut parts) => {
                    let proofs = parts.pop().unwrap_or_default();
                    if self.landed(&p.record.id, proofs).is_ok() {
                        landed += 1;
                    }
                }
                Err(e) => {
                    // Still unspent: the pool never took them.
                    if client.all_unspent(&p.plan.inputs).await == Ok(true) {
                        let _ = self.dropped(&p.record.id);
                    }
                    tracing::warn!(swap = %p.record.id, error = %e, "ehash swap still waiting on the pool");
                }
            }
        }
        landed
    }
}

/// The pots holding the ehash reserve, when it is on and `pool` is one of
/// its pools (the expired-epoch pool and its backups).
fn reserve_pots(
    s: &CheckoutState,
    pool: &str,
) -> Option<std::sync::Arc<hashu_mint::expired_pot::Pots>> {
    if !s.controls.ehash_reserve() {
        return None;
    }
    let p = crate::expired::operator()?;
    p.pools()
        .iter()
        .any(|(m, _)| m == pool)
        .then(|| p.pots.clone())
}

/// Check that `mint_url` is an ehash pool: it publishes its epochs at
/// `GET /v1/ehash/epochs`, at least one of them with a share scale.
pub async fn check_ehash_mint(mint_url: &str) -> Result<(), String> {
    let epochs = hashpool::Client::new(mint_url)
        .epochs()
        .await
        .map_err(|e| format!("{mint_url} didn't answer as an ehash pool ({e})"))?;
    if !epochs
        .iter()
        .any(|e| hashpool::tih_per_ehash(e.share_scale).is_some())
    {
        return Err(format!(
            "{mint_url} lists no epoch with a share scale, so its ehash has no fixed work to swap for TiH"
        ));
    }
    Ok(())
}

pub(crate) fn routes() -> axum::Router<Arc<CheckoutState>> {
    axum::Router::new()
        .route("/checkout/api/ehash/swap", post(swap).options(preflight))
        .layer(from_fn(allow_any_origin))
}

/// What a wallet posts: a NUT-18-style payload of ehash from one pool.
#[derive(Debug, Deserialize)]
struct Payload {
    mint: String,
    #[serde(default)]
    unit: Option<String>,
    proofs: Proofs,
    /// The TiH the wallet expects: refused if the pool's scale says
    /// otherwise, so a scale change never surprises anyone.
    #[serde(default)]
    expect_tih: Option<u64>,
}

fn bad(msg: impl ToString) -> Response {
    err(StatusCode::BAD_REQUEST, msg)
}

fn nothing_spent(msg: impl std::fmt::Display) -> String {
    format!("{msg}. Nothing was spent")
}

/// `POST /checkout/api/ehash/swap` `{ mint, unit?, proofs, expect_tih? }`:
/// ehash from a trusted pool in, a TiH token out.
async fn swap(State(s): State<Arc<CheckoutState>>, body: Bytes) -> Response {
    let Some(inbox) = s.ehash_inbox.clone() else {
        return bad("this mine takes no ehash");
    };
    let p: Payload = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => return bad(format!("not an ehash payment: {e}")),
    };
    let Some(pool) = s.controls.trusted_ehash_mint(&p.mint) else {
        let list = s.controls.trusted_ehash_mints();
        return bad(if list.is_empty() {
            "this mine takes no ehash".to_string()
        } else {
            nothing_spent(format!(
                "this mine takes ehash only from {}",
                list.join(", ")
            ))
        });
    };
    if p.proofs.is_empty() {
        return bad("the payment holds no proofs");
    }
    let _turn = inbox.turn.lock().await;
    match run_swap(&s, &inbox, &pool, p).await {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

async fn run_swap(
    s: &CheckoutState,
    inbox: &EhashInbox,
    pool: &str,
    p: Payload,
) -> Result<Value, Response> {
    let client = hashpool::Client::new(pool);
    let gw = |e: String| err(StatusCode::BAD_GATEWAY, e);
    // The unit is the pool's word for the proofs' keysets, not the
    // payload's.
    let units = client.keyset_units().await.map_err(|e| {
        gw(nothing_spent(format!(
            "{pool} didn't list its keysets: {e}"
        )))
    })?;
    let mut unit: Option<&String> = None;
    for proof in &p.proofs {
        let Some(u) = units.get(&proof.keyset_id.to_string()) else {
            return Err(bad(nothing_spent(format!(
                "{pool} doesn't know keyset {}: this isn't its ehash",
                proof.keyset_id
            ))));
        };
        if unit.is_some_and(|x| x != u) {
            return Err(bad(nothing_spent(
                "the payment mixes ehash of more than one day: send one day at a time",
            )));
        }
        unit = Some(u);
    }
    let unit = unit.cloned().unwrap_or_default();
    if !hashpool::is_share_unit(&unit) {
        return Err(bad(nothing_spent(format!("these are {unit}, not ehash"))));
    }
    if p.unit
        .as_deref()
        .is_some_and(|u| !u.eq_ignore_ascii_case(&unit))
    {
        return Err(bad(nothing_spent(format!(
            "the proofs are {unit}, not {}",
            p.unit.unwrap_or_default()
        ))));
    }
    // The work per ehash, as the pool publishes it today.
    let epochs = client.epochs().await.map_err(|e| {
        gw(nothing_spent(format!(
            "{pool} didn't list its ehash epochs: {e}"
        )))
    })?;
    let epoch = epochs.iter().find(|e| e.unit == unit).ok_or_else(|| {
        bad(nothing_spent(format!(
            "{pool} doesn't list {unit} among its ehash epochs, so its work per ehash isn't known"
        )))
    })?;
    let day = epoch
        .number
        .map_or_else(String::new, |n| format!(" (day {n})"));
    // Only the day still being mined: its ehash is worth today's hashprice.
    // An ended day's pay is fixed by then, so taking it 1:1 by work would
    // let a holder wait and swap only when hashprice rose (a free option).
    if epoch.stage() != "mining" {
        return Err(bad(nothing_spent(format!(
            "{unit}{day} has ended at {pool}: only today's ehash swaps for TiH. Convert it to sats at the pool, then buy TiH with them"
        ))));
    }
    let (Some(scale), Some(rate)) = (
        epoch.share_scale,
        hashpool::tih_per_ehash(epoch.share_scale),
    ) else {
        return Err(bad(nothing_spent(format!(
            "{unit}{day} is a flat epoch at {pool}: one ehash per share whatever its difficulty, so it stands for no fixed work"
        ))));
    };
    let ehash = hashpool::total(&p.proofs);
    let tih = ehash
        .checked_mul(rate)
        .ok_or_else(|| bad(nothing_spent("too much ehash at once")))?;
    if p.expect_tih.is_some_and(|x| x != tih) {
        return Err(err(
            StatusCode::CONFLICT,
            nothing_spent(format!(
                "{ehash} ehash of {unit}{day} is {tih} TiH at {pool}'s share scale {scale} now, not {}",
                p.expect_tih.unwrap_or_default()
            )),
        ));
    }
    if tih < MIN_PURCHASE_TIH {
        return Err(bad(nothing_spent(format!(
            "{ehash} ehash is {tih} TiH; the smallest swap is {MIN_PURCHASE_TIH} TiH ({} ehash of this day)",
            MIN_PURCHASE_TIH.div_ceil(rate)
        ))));
    }
    if tih > s.max_tih {
        return Err(bad(nothing_spent(format!(
            "{ehash} ehash is {tih} TiH; the most at once is {} TiH",
            s.max_tih
        ))));
    }
    if s.controls.issuance_paused() {
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            nothing_spent("the operator has paused sales; try again later"),
        ));
    }
    if let Some(why) = s.controls.current_epoch_closed() {
        return Err(err(StatusCode::SERVICE_UNAVAILABLE, nothing_spent(why)));
    }
    if let Err(e) = s
        .controls
        .capacity
        .check(tih, hashu_mint::capacity::now_ms())
    {
        return Err(err(StatusCode::CONFLICT, nothing_spent(e)));
    }
    match client.all_unspent(&p.proofs).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(bad(nothing_spent(
                "some of this ehash is already spent or in use at the pool",
            )))
        }
        Err(e) => {
            return Err(gw(nothing_spent(format!(
                "{pool} couldn't check the ehash: {e}"
            ))))
        }
    }
    // The TiH quote first: if the mine can't sell, nothing is taken.
    let Some(method) = s.methods.first().cloned() else {
        return Err(err(
            StatusCode::CONFLICT,
            nothing_spent("this mine sells over no payment rail"),
        ));
    };
    let wallet = fresh_wallet(&s.internal_url)
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let (quote_id, _) = new_quote(s, &wallet, &method, tih)
        .await
        .map_err(|e| gw(nothing_spent(format!("the mine refused the quote: {e}"))))?;
    let plan = client
        .plan_split(p.proofs.clone(), &[ehash])
        .await
        .map_err(|e| gw(nothing_spent(format!("{pool}: {e}"))))?;
    let record = SwapRecord {
        id: hex::encode(rand::random::<[u8; 8]>()),
        at_ms: now_ms(),
        mint: pool.to_string(),
        unit: unit.clone(),
        ehash,
        share_scale: scale,
        tih,
        quote: quote_id.clone(),
        issued: false,
        reserve: false,
    };
    let id = record.id.clone();
    inbox
        .begin(PendingSwap {
            record,
            plan: plan.clone(),
        })
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, nothing_spent(e)))?;
    let proofs = match client.finish_split(&plan).await {
        Ok(mut parts) => parts.pop().unwrap_or_default(),
        Err(e) => {
            if client.all_unspent(&p.proofs).await == Ok(true) {
                let _ = inbox.dropped(&id);
                return Err(bad(nothing_spent(format!("{pool} refused the ehash: {e}"))));
            }
            tracing::error!(swap = %id, pool, error = %e, "ehash swap sent; the pool's answer was lost");
            return Err(gw(format!(
                "{pool} took the ehash but its answer was lost ({e}). The mine keeps trying to restore it; ask the operator about swap {id}"
            )));
        }
    };
    let kept = proofs.clone();
    let record = inbox.landed(&id, proofs).map_err(|e| {
        tracing::error!(swap = %id, error = %e, "ehash swapped but not saved");
        err(StatusCode::INTERNAL_SERVER_ERROR, e)
    })?;
    // Taken at a reserve pool while the reserve is on, it backs the TiH
    // issued for it (#257).
    if let Some(pots) = reserve_pots(s, pool) {
        match inbox.to_reserve(&id, pool, &unit, &kept, &pots) {
            Ok(()) => {
                tracing::info!(swap = %id, pool, %unit, ehash, "swapped ehash went into the reserve")
            }
            Err(e) => {
                tracing::error!(swap = %id, error = %e, "swapped ehash went into the reserve but is still listed as the operator's")
            }
        }
    }
    tracing::info!(swap = %id, pool, %unit, ehash, tih, "ehash taken for TiH");
    let issued =
        mint_marked_paid(s, &s.mint, &wallet, &method, &quote_id, tih, PAYMENT_PREFIX).await;
    let tih_proofs = match issued {
        Ok((proofs, _)) => proofs,
        Err((_, e)) => {
            tracing::error!(swap = %id, quote = %quote_id, error = %e, "ehash taken but the TiH weren't minted");
            return Err(gw(format!(
                "the mine took the ehash but minting the {tih} TiH failed ({e}); ask the operator about swap {id} (quote {quote_id})"
            )));
        }
    };
    let _ = inbox.issued(&id);
    let token = Token::new(
        MintUrl::from_str(&s.public_url).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?,
        tih_proofs,
        Some(format!("{tih} TiH for {ehash} ehash from {pool}")),
        CurrencyUnit::Custom("tih".into()),
    )
    .to_string();
    Ok(json!({
        "swap_id": record.id,
        "token": token,
        "amount_tih": tih,
        "ehash": ehash,
        "unit": unit,
        "epoch": epoch.number,
        "share_scale": scale,
        "tih_per_ehash": rate,
        "mint": pool,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: &str, mint: &str) -> SwapRecord {
        SwapRecord {
            id: id.into(),
            at_ms: 1,
            mint: mint.into(),
            unit: "hash_ab_1".into(),
            ehash: 32,
            share_scale: 13,
            tih: 1024,
            quote: "q".into(),
            issued: false,
            reserve: false,
        }
    }

    fn proof(amount: u64) -> cdk::nuts::Proof {
        use std::str::FromStr;
        let c: cdk::nuts::PublicKey = cdk::nuts::SecretKey::generate().public_key();
        cdk::nuts::Proof::new(
            amount.into(),
            cdk::nuts::Id::from_str("009a1f293253e41e").unwrap(),
            cdk::secret::Secret::generate(),
            c,
        )
    }

    #[test]
    fn swapped_ehash_moves_into_the_reserve() {
        let inbox = EhashInbox::open(None).unwrap();
        let pots = hashu_mint::expired_pot::Pots::open(None).unwrap();
        inbox
            .begin(PendingSwap {
                record: rec("a", "https://p"),
                plan: plan(),
            })
            .unwrap();
        let mine = vec![proof(16), proof(16)];
        let other = proof(4);
        inbox.landed("a", mine.clone()).unwrap();
        inbox.hold("https://p", "hash_ab_1", vec![other]).unwrap();
        inbox
            .to_reserve("a", "https://p", "hash_ab_1", &mine, &pots)
            .unwrap();
        // The operator keeps only what wasn't this swap's.
        assert_eq!(inbox.held("https://p")["hash_ab_1"], 4);
        assert!(inbox.swaps()[0].reserve);
        let r = pots.reserve();
        assert_eq!(r.held()["hash_ab_1"], 32);
        assert_eq!(r.unit_mints["hash_ab_1"], "https://p");
    }

    fn plan() -> SplitPlan {
        SplitPlan {
            inputs: vec![],
            keyset: serde_json::from_value(json!({
                "id": "00ffd48b8f5ecf80", "unit": "hash_ab_1", "keys": {}
            }))
            .unwrap(),
            parts: vec![vec![]],
        }
    }

    #[test]
    fn the_inbox_keeps_swaps_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = EhashInbox::in_data_dir(dir.path()).unwrap();
        assert!(inbox.held("https://p").is_empty());
        inbox
            .begin(PendingSwap {
                record: rec("a", "https://p"),
                plan: plan(),
            })
            .unwrap();
        assert_eq!(inbox.pending().len(), 1);
        assert_eq!(inbox.summary("https://p")["pending"], 1);
        assert!(inbox.landed("nope", vec![]).is_err());
        let r = inbox.landed("a", vec![]).unwrap();
        assert_eq!(r.tih, 1024);
        assert!(inbox.pending().is_empty());
        inbox.issued("a").unwrap();
        inbox
            .begin(PendingSwap {
                record: rec("b", "https://p"),
                plan: plan(),
            })
            .unwrap();
        inbox.dropped("b").unwrap();
        // Read back from the file.
        let again = EhashInbox::in_data_dir(dir.path()).unwrap();
        assert_eq!(
            again.swaps(),
            vec![SwapRecord {
                issued: true,
                ..rec("a", "https://p")
            }]
        );
        assert!(again.pending().is_empty());
        assert!(again.proofs("https://p", "hash_ab_1").is_empty());
        let sum = again.summary("https://p");
        assert_eq!(sum["tih_issued"], 1024);
        assert_eq!(sum["swaps"], 1);
        assert_eq!(again.summary("https://other")["swaps"], 0);
        // A broken file is an error, not an empty inbox.
        std::fs::write(dir.path().join("ehash-inbox.json"), b"{").unwrap();
        assert!(EhashInbox::in_data_dir(dir.path()).is_err());
        // An unwritable path refuses the change and keeps the old state.
        let bad = EhashInbox::open(Some(dir.path().join("missing/x.json"))).unwrap();
        assert!(bad
            .begin(PendingSwap {
                record: rec("c", "https://p"),
                plan: plan(),
            })
            .is_err());
        assert!(bad.pending().is_empty());
        assert!(EhashInbox::open(Some(dir.path().to_path_buf())).is_err());
    }

    #[test]
    fn records_are_capped() {
        let inbox = EhashInbox::open(None).unwrap();
        for i in 0..MAX_RECORDS + 3 {
            let id = format!("s{i}");
            inbox
                .begin(PendingSwap {
                    record: rec(&id, "https://p"),
                    plan: plan(),
                })
                .unwrap();
            inbox.landed(&id, vec![]).unwrap();
        }
        let swaps = inbox.swaps();
        assert_eq!(swaps.len(), MAX_RECORDS);
        assert_eq!(swaps[0].id, "s3");
        let sum = inbox.summary("https://p");
        assert_eq!(sum["unissued"].as_array().unwrap().len(), MAX_RECORDS);
    }
}
