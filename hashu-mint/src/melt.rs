//! Custom melt method `hashrate`: redeem `TiH` vouchers for routed hashrate.
//! ARCHITECTURE.md §5.1, §7.
//!
//! cdk treats a custom melt method as a payment backend. `HashrateMelter`
//! is that backend, registered for `(TiH, "hashrate")`:
//!
//! - **quote**: the request string carries `{pool_url, worker_name,
//!   amount_tih}`. The quote splits `amount_tih` in two: `amount` is the
//!   floor (`min_tih`), which the redeemer pays however little is
//!   delivered, and `fee` (cdk's fee reserve) is the rest. The mint
//!   requires melted proofs ≥ amount + fee, so the redeemer still melts the
//!   full `amount_tih`. Putting the refundable part in the fee reserve is
//!   what makes a stock cdk wallet send blank outputs (NUT-08) for it, the
//!   same way it does for a Lightning fee reserve.
//! - **melt**: opens a redemption in the shared [`RedemptionLedger`] and
//!   returns `Pending`. The proofs stay pending while shares accumulate.
//! - **finish**: when the redemption ends (the proxy credits its last
//!   needed share, or someone settles it), the ledger tells the melter,
//!   and its payment event stream reports `PaymentSuccessful` for the
//!   melt's quote. cdk finalizes the melt right then: inputs spent, change
//!   signed. A settled redemption reports only its delivered `TiH` as
//!   `total_spent`, and cdk signs the blanks for the difference: the
//!   redeemer gets the undelivered hashrate back as fresh `TiH`.
//! - **check**: `check_outgoing_payment` answers the same state when a
//!   wallet checks the quote, or when cdk rechecks pending melts at start.
//!
//! Incoming payments and invoices do not apply to this method.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cdk::cdk_payment::{
    CreateIncomingPaymentResponse, Error, Event, IncomingPaymentOptions, MakePaymentResponse,
    MintPayment, OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse, SettingsResponse,
    WaitPaymentResponse,
};
use cdk::mint::QuoteId;
use cdk::nuts::{CurrencyUnit, MeltQuoteState};
use cdk::Amount;
use futures::stream::{self, BoxStream};
use hashu_core::availability::RigsDown;
use hashu_core::redemption::{
    PoolTarget, Redemption, RedemptionId, RedemptionLedger, RedemptionState, MAX_FALLBACK_POOLS,
};
use serde::{Deserialize, Serialize};

use crate::pool_allowlist::{unlisted_refusal, PoolAllowlist};
use crate::sweep::{SweepRequest, Sweeper};
use tokio::sync::Notify;

/// Method name as it appears in melt requests and NUT-05 settings.
pub const METHOD: &str = "hashrate";

/// Unit string for tebihash vouchers (see `hashu_core::denom`).
const TIH: &str = hashu_core::denom::UNIT_TIH;

/// Smallest accepted redemption, in TiH: 2^10 = 1 PiH (≈ 0.31 THH).
///
/// The old 1 THH floor came from the voucher unit. With TiH vouchers the
/// limit is the redeemer's pool instead: work is credited one accepted
/// share at a time, and a share at difficulty D is D / 256 TiH. Pools that
/// start at difficulty 262,144 (F2Pool, OCEAN) credit 1,024 TiH per share,
/// so a smaller redemption to them is still filled by one whole share. It
/// is also about a minute of a 20 TH/s rig and 15 minutes of a Bitaxe, so
/// the seconds lost to a pool switch stay a small fraction of it.
pub const DEFAULT_MIN_TIH: u64 = 1 << 10;

/// Payload carried in the melt request's `request` string (JSON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HashrateRequest {
    /// Redeemer's stratum endpoint, e.g. `stratum+tcp://pool.example:3333`.
    pub pool_url: String,
    /// Worker name the redeemer's pool expects.
    pub worker_name: String,
    /// Password for the worker, if the pool needs one (default `x`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_password: Option<String>,
    /// `TiH` to redeem. Must be covered by the melted proofs.
    pub amount_tih: u64,
    /// Pools to fail over to, in order, when `pool_url` is unreachable or
    /// refuses the work (at most [`MAX_FALLBACK_POOLS`]). Each names its
    /// own worker. Shares on any of them fill this redemption.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_pools: Vec<PoolTarget>,
    /// Optional wallet-chosen value that makes the request unique. The
    /// redemption id is derived from the request string, and cdk refuses a
    /// second melt of an identical request, so a wallet that redeems the
    /// same amount to the same pool and worker twice sets a fresh nonce.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    /// Hex SHA-256 (64 lowercase hex characters) of a 32-byte secret the
    /// wallet keeps. Showing the secret to
    /// `POST /checkout/api/redemption/{id}/{stop,pause,resume}` lets the
    /// redeemer stop or pause the redemption. Without it only the operator
    /// can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_hash: Option<String>,
    /// Mine the primary pool's work to the mine's own key there and pass
    /// the ehash on (see [`crate::sweep`]). Only to a mint the mine lists
    /// in its settings' `ehash_sweep`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ehash_sweep: Option<SweepRequest>,
}

impl HashrateRequest {
    /// Parse and validate the request string. Checks the shape only, not
    /// the minimum amount, which the melter enforces.
    pub fn parse(request: &str) -> Result<Self, Error> {
        let parsed: Self = serde_json::from_str(request)
            .map_err(|e| Error::Custom(format!("invalid hashrate request: {e}")))?;
        if !is_routable_pool_url(&parsed.pool_url) {
            return Err(Error::Custom(
                "pool_url must be stratum+tcp://host:port, stratum+ssl://host:port or stratum2+tcp://host[:port]/<authority key>".into(),
            ));
        }
        if parsed.worker_name.is_empty() {
            return Err(Error::Custom("worker_name must not be empty".into()));
        }
        if parsed.fallback_pools.len() > MAX_FALLBACK_POOLS {
            return Err(Error::Custom(format!(
                "at most {MAX_FALLBACK_POOLS} fallback_pools"
            )));
        }
        if let Some(h) = &parsed.stop_hash {
            if !is_stop_hash(h) {
                return Err(Error::Custom(
                    "stop_hash must be 64 lowercase hex characters".into(),
                ));
            }
        }
        if let Some(sw) = &parsed.ehash_sweep {
            sw.parse(&parsed.worker_name).map_err(Error::Custom)?;
        }
        for (i, p) in parsed.fallback_pools.iter().enumerate() {
            if !is_routable_pool_url(&p.pool_url) {
                return Err(Error::Custom(format!(
                    "fallback_pools[{i}].pool_url must be stratum+tcp://host:port, stratum+ssl://host:port or stratum2+tcp://host[:port]/<authority key>"
                )));
            }
            if p.worker_name.is_empty() {
                return Err(Error::Custom(format!(
                    "fallback_pools[{i}].worker_name must not be empty"
                )));
            }
        }
        Ok(parsed)
    }

    /// The redemption this request opens, before floor and supplier.
    pub fn redemption(self, id: RedemptionId) -> Redemption {
        self.redemption_swept(id, None)
    }

    /// [`Self::redemption`], its primary pool mined as `sweeper`'s worker
    /// when the request asks for a sweep (as the redeemer's own without a
    /// sweeper).
    pub fn redemption_swept(self, id: RedemptionId, sweeper: Option<&dyn Sweeper>) -> Redemption {
        let worker = match (&self.ehash_sweep, sweeper) {
            (Some(sw), Some(s)) => match s.worker(&sw.mint, &self.worker_name) {
                Ok(w) => w,
                Err(e) => {
                    tracing::warn!(redemption = %id, error = %e, "can't sweep: mining to the redeemer's own key");
                    self.worker_name
                }
            },
            _ => self.worker_name,
        };
        Redemption::new(id, self.amount_tih, self.pool_url, worker)
            .with_password(self.worker_password)
            .with_fallbacks(self.fallback_pools)
            .with_stop_hash(self.stop_hash)
    }
}

/// 64 lowercase hex characters: a SHA-256 in hex.
pub fn is_stop_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether the proxy can dial `pool_url`: `stratum+tcp://host:port` or
/// `stratum+ssl://host:port`, with a port and no path, or Stratum V2's
/// `stratum2+tcp://host[:port]/<authority key>`. Checked at quote time so a
/// wallet can't pay for a redemption the router would skip. Mirrors
/// `hashu_proxy::upstream::normalize_upstream`, which this crate can't
/// depend on.
pub fn is_routable_pool_url(pool_url: &str) -> bool {
    if let Some(rest) = pool_url.strip_prefix("stratum2+tcp://") {
        return is_routable_sv2(rest);
    }
    let Some(rest) = pool_url
        .strip_prefix("stratum+tcp://")
        .or_else(|| pool_url.strip_prefix("stratum+ssl://"))
    else {
        return false;
    };
    match rest.rsplit_once(':') {
        Some((host, port)) => {
            !host.is_empty() && !rest.contains('/') && port.parse::<u16>().is_ok_and(|p| p > 0)
        }
        None => false,
    }
}

/// `host[:port]/<key>` of a Stratum V2 URL. The key is SRI's encoding of
/// the pool's Noise authority key: base58check of a 2-byte version (1)
/// and a 32-byte x-only public key. The proxy checks the curve point when
/// it dials.
fn is_routable_sv2(rest: &str) -> bool {
    let Some((hostport, key)) = rest.split_once('/') else {
        return false;
    };
    let key = key.trim_end_matches('/');
    let key_ok = bs58::decode(key)
        .with_check(None)
        .into_vec()
        .is_ok_and(|b| b.len() == 34 && b[..2] == [1, 0]);
    let host_ok = match hostport.rsplit_once(':') {
        Some((h, p)) if !p.contains(']') => !h.is_empty() && p.parse::<u16>().is_ok_and(|p| p > 0),
        _ => !hostport.is_empty(),
    };
    key_ok && host_ok && !key.contains('/')
}

/// `hashrate` melt backend. Holds a handle to the shared ledger so that
/// the proxy path and the melt path see the same redemptions.
#[derive(Debug)]
pub struct HashrateMelter {
    ledger: Arc<RedemptionLedger>,
    min_tih: u64,
    max_tih: Option<u64>,
    /// The registered supplier whose mint this is; `None` for the
    /// operator's own mint. Its redemptions go only to that supplier's rigs.
    supplier: Option<String>,
    /// Whether this mint's rigs are down: then it quotes no redemptions.
    rigs: Option<Arc<RigsDown>>,
    /// Refuse pools reached over plain `stratum+tcp://` (see
    /// [`is_encrypted_pool_url`]).
    encrypted_only: bool,
    /// Pools redemptions may go to (`HASHU_REDEEM_POOLS`).
    pools: Arc<PoolAllowlist>,
    /// cdk's melt quote for each of this mint's open redemptions, until
    /// the redemption ends and its payment event goes out.
    quotes: Arc<Mutex<HashMap<RedemptionId, QuoteId>>>,
    /// Woken by the ledger whenever any redemption ends.
    finished: Arc<Notify>,
    /// Who passes on ehash from the pools it sweeps (see [`crate::sweep`]).
    sweeper: Option<Arc<dyn Sweeper>>,
}

impl HashrateMelter {
    pub fn new(ledger: Arc<RedemptionLedger>) -> Self {
        let finished = Arc::new(Notify::new());
        let wake = Arc::downgrade(&finished);
        ledger.on_finished(Box::new(move |_| {
            if let Some(n) = wake.upgrade() {
                // Stores a permit when no stream is waiting yet, so an end
                // that lands between two scans is never missed.
                n.notify_one();
            }
        }));
        Self {
            ledger,
            min_tih: DEFAULT_MIN_TIH,
            max_tih: None,
            supplier: None,
            rigs: None,
            encrypted_only: false,
            pools: Arc::default(),
            quotes: Arc::default(),
            finished,
            sweeper: None,
        }
    }

    /// Sweep ehash for requests that ask (see [`crate::sweep`]).
    pub fn with_sweeper(mut self, sweeper: Arc<dyn Sweeper>) -> Self {
        self.sweeper = Some(sweeper);
        self
    }

    /// Learn the quote of every pending `hashrate` melt in `quotes` (this
    /// mint's database at start), so their redemptions report payment
    /// success when they end, like the ones melted since. Call before the
    /// mint starts. Returns how many it tracks.
    pub fn track_pending_quotes(&self, quotes: &[cdk::mint::MeltQuote]) -> usize {
        let hashrate = cdk::nuts::PaymentMethod::Custom(METHOD.into());
        let mut map = self.lock_quotes();
        let mut n = 0;
        for q in quotes
            .iter()
            .filter(|q| q.payment_method == hashrate && q.state == MeltQuoteState::Pending)
        {
            map.insert(self.id_for(&q.request.to_string()), q.id.clone());
            n += 1;
        }
        drop(map);
        // Any of them may have ended while the mint was down.
        self.finished.notify_one();
        n
    }

    /// Report `quote` paid once redemption `id` ends. The wake-up covers a
    /// redemption that ended before it was tracked.
    fn track(&self, id: RedemptionId, quote: QuoteId) {
        self.lock_quotes().insert(id, quote);
        self.finished.notify_one();
    }

    fn lock_quotes(&self) -> std::sync::MutexGuard<'_, HashMap<RedemptionId, QuoteId>> {
        self.quotes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Refuse redemptions whose pool or backup pools are plain
    /// `stratum+tcp://`: on that link anyone in the path can read the
    /// worker name and redirect the shares (see [`is_encrypted_pool_url`]).
    pub fn with_encrypted_pools_only(mut self, on: bool) -> Self {
        self.encrypted_only = on;
        self
    }

    /// Redeem only to the pools in `pools` (`HASHU_REDEEM_POOLS`).
    pub fn with_pool_allowlist(mut self, pools: Arc<PoolAllowlist>) -> Self {
        self.pools = pools;
        self
    }

    /// Refuse to quote redemptions while this mint's rigs are down (see
    /// [`hashu_core::availability`]): nothing could deliver them.
    pub fn with_rigs(mut self, rigs: Arc<RigsDown>) -> Self {
        self.rigs = Some(rigs);
        self
    }

    /// Melter for supplier `name`'s mint: its redemptions carry the name,
    /// so only that supplier's rigs fill them, and their ids are scoped to
    /// it so two mints never share one redemption.
    pub fn with_supplier(mut self, name: impl Into<String>) -> Self {
        self.supplier = Some(name.into());
        self
    }

    fn id_for(&self, request: &str) -> RedemptionId {
        redemption_id_in(self.supplier.as_deref(), request)
    }

    fn open_redemption(&self, r: Redemption) -> Redemption {
        r.with_supplier(self.supplier.clone())
    }

    /// Largest accepted redemption. cdk's melt limits only see the quote
    /// amount, which is the floor, so the melter checks the full amount.
    pub fn with_max_tih(mut self, max_tih: u64) -> Self {
        self.max_tih = Some(max_tih);
        self
    }

    /// Non-refundable part of a redemption of `amount_tih`: the minimum
    /// redemption, at least 1 so the quote amount is never zero.
    fn floor_for(&self, amount_tih: u64) -> u64 {
        self.min_tih.max(1).min(amount_tih)
    }

    pub fn with_min_tih(mut self, min_tih: u64) -> Self {
        self.min_tih = min_tih;
        self
    }

    /// The unit this backend accepts. Lowercase, because cdk lowercases
    /// custom units whenever it serialises them (mint info, database,
    /// wire): a wallet's `TiH` arrives as `Custom("tih")`.
    pub fn unit() -> CurrencyUnit {
        CurrencyUnit::Custom(TIH.to_lowercase().into())
    }

    fn check_unit(&self, unit: &CurrencyUnit) -> Result<(), Error> {
        if *unit != Self::unit() {
            return Err(Error::UnsupportedUnit);
        }
        Ok(())
    }

    fn validated(&self, request: &str) -> Result<HashrateRequest, Error> {
        let req = HashrateRequest::parse(request)?;
        if req.amount_tih < self.min_tih {
            return Err(Error::Custom(format!(
                "amount_tih {} is below the minimum of {}",
                req.amount_tih, self.min_tih
            )));
        }
        if let Some(max) = self.max_tih.filter(|m| req.amount_tih > *m) {
            return Err(Error::Custom(format!(
                "amount_tih {} is above the maximum of {max}",
                req.amount_tih
            )));
        }
        let urls = std::iter::once(req.pool_url.as_str())
            .chain(req.fallback_pools.iter().map(|p| p.pool_url.as_str()));
        if let Some(u) = self.pools.first_refused(urls) {
            return Err(Error::Custom(unlisted_refusal(u)));
        }
        if let Some(sw) = &req.ehash_sweep {
            match &self.sweeper {
                Some(s) => s
                    .check(sw, &req.pool_url, &req.worker_name)
                    .map_err(Error::Custom)?,
                None => {
                    return Err(Error::Custom(
                        "this mine doesn't pass on ehash: leave out ehash_sweep".into(),
                    ))
                }
            }
        }
        if self.encrypted_only {
            let urls = std::iter::once(&req.pool_url)
                .chain(req.fallback_pools.iter().map(|p| &p.pool_url));
            if let Some(u) = urls.into_iter().find(|u| !is_encrypted_pool_url(u)) {
                return Err(Error::Custom(unencrypted_refusal(u)));
            }
        }
        Ok(req)
    }
}

/// Whether the proxy's link to `pool_url` is encrypted and checks who the
/// pool is: `stratum+ssl://` (TLS, certificate checked against the public
/// CA roots) or Stratum V2's `stratum2+tcp://` (Noise, pinned to the
/// authority key in the URL). Plain `stratum+tcp://` is neither, so
/// anyone on the path can pose as the pool and take the shares.
pub fn is_encrypted_pool_url(pool_url: &str) -> bool {
    is_routable_pool_url(pool_url)
        && (pool_url.starts_with("stratum+ssl://") || pool_url.starts_with("stratum2+tcp://"))
}

/// Why a mint that takes only encrypted pools refuses `pool_url`.
pub fn unencrypted_refusal(pool_url: &str) -> String {
    format!(
        "this mint only redeems to encrypted pools: use a stratum+ssl:// (TLS) or stratum2+tcp:// (Stratum V2) URL, not {pool_url}"
    )
}

/// Redemption id for a melt request: the first 16 bytes of the SHA-256 of
/// the request string.
///
/// It has to be known at quote time. cdk stores the quote's lookup id, and
/// when `make_payment` returns `Pending` it keeps checking that id, not the
/// one `make_payment` returns; and `make_payment` is only handed the
/// request, not the quote. Deriving the id from the request ties the two
/// together. Identical requests share an id, which cdk treats like two
/// quotes for one invoice: once one is pending or paid the other is
/// refused, so nobody pays twice for one redemption.
pub fn redemption_id_for(request: &str) -> RedemptionId {
    redemption_id_in(None, request)
}

/// [`redemption_id_for`] on supplier `supplier`'s mint. Every mint in one
/// process writes to the same ledger, so a supplier's ids hash the name in
/// too: the same request melted on two mints is two redemptions. The
/// operator's mint (`None`) keeps the plain hash, so its existing ids hold.
pub fn redemption_id_in(supplier: Option<&str>, request: &str) -> RedemptionId {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    if let Some(s) = supplier {
        h.update(b"hashu-supplier:");
        h.update(s.as_bytes());
        h.update(b"\n");
    }
    h.update(request.as_bytes());
    let digest = h.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest[..16]);
    RedemptionId::from_bytes(id)
}

/// Lookup id the mint stores for a redemption. Its hex is the handle.
fn lookup_id(id: &RedemptionId) -> PaymentIdentifier {
    PaymentIdentifier::CustomId(id.to_string())
}

fn parse_lookup_id(payment_identifier: &PaymentIdentifier) -> Result<RedemptionId, Error> {
    let PaymentIdentifier::CustomId(s) = payment_identifier else {
        return Err(Error::Custom("hashrate expects a custom lookup id".into()));
    };
    let bytes = hex::decode(s).map_err(|e| Error::Custom(format!("bad redemption id: {e}")))?;
    let bytes: [u8; 16] = bytes
        .try_into()
        .map_err(|_| Error::Custom("redemption id must be 16 bytes".into()))?;
    Ok(RedemptionId::from_bytes(bytes))
}

/// Reopen, in `ledger`, every pending `hashrate` melt quote the mint's
/// database holds but the ledger does not know. Run before the mint starts
/// so cdk's startup check finds the redemption.
///
/// The ledger journal normally restores these with their progress. This
/// covers a journal that is missing (state from before persistence, or a
/// lost file): the redemption restarts from zero credited hashes, so the
/// redeemer is owed at least what they melted, never less, and the
/// proofs cdk holds pending can still settle instead of hanging forever.
/// Returns the ids reopened.
pub fn reopen_pending_quotes(
    ledger: &RedemptionLedger,
    quotes: &[cdk::mint::MeltQuote],
) -> Vec<RedemptionId> {
    reopen_pending_quotes_in(None, ledger, quotes)
}

/// [`reopen_pending_quotes`] for supplier `supplier`'s mint.
pub fn reopen_pending_quotes_in(
    supplier: Option<&str>,
    ledger: &RedemptionLedger,
    quotes: &[cdk::mint::MeltQuote],
) -> Vec<RedemptionId> {
    reopen_pending_quotes_swept(supplier, ledger, quotes, None)
}

/// [`reopen_pending_quotes_in`], sweeps mined as `sweeper`'s worker.
pub fn reopen_pending_quotes_swept(
    supplier: Option<&str>,
    ledger: &RedemptionLedger,
    quotes: &[cdk::mint::MeltQuote],
    sweeper: Option<&dyn Sweeper>,
) -> Vec<RedemptionId> {
    let hashrate = cdk::nuts::PaymentMethod::Custom(METHOD.into());
    let mut reopened = Vec::new();
    for quote in quotes {
        if quote.payment_method != hashrate || quote.state != MeltQuoteState::Pending {
            continue;
        }
        let request = quote.request.to_string();
        let id = redemption_id_in(supplier, &request);
        if ledger.get(&id).is_some() {
            continue;
        }
        let Ok(req) = HashrateRequest::parse(&request) else {
            tracing::warn!(quote = %quote.id, "pending hashrate quote has an unreadable request");
            continue;
        };
        let floor = req.amount_tih.saturating_sub(quote.fee_reserve().value());
        if let (Some(sw), Some(s)) = (&req.ehash_sweep, sweeper) {
            s.opened(id, sw, &req.worker_name);
        }
        let r = req
            .redemption_swept(id, sweeper)
            .with_floor(floor)
            .with_supplier(supplier.map(str::to_string));
        if ledger.open(r).is_ok() {
            tracing::warn!(quote = %quote.id, redemption = %id, "reopened pending redemption missing from the ledger journal");
            reopened.push(id);
        }
    }
    reopened
}

/// The payment event for `id` if it has ended: what
/// `check_outgoing_payment` would answer, as cdk's `PaymentSuccessful`.
fn finished_event(
    ledger: &RedemptionLedger,
    supplier: Option<&str>,
    id: &RedemptionId,
    quote_id: QuoteId,
) -> Option<Event> {
    let r = ledger
        .get(id)
        .filter(|r| r.is_finished() && r.supplier.as_deref() == supplier)?;
    Some(Event::PaymentSuccessful {
        quote_id,
        details: MakePaymentResponse {
            payment_lookup_id: lookup_id(id),
            payment_proof: None,
            status: MeltQuoteState::Paid,
            total_spent: Amount::new(r.spent_tih(), HashrateMelter::unit()),
        },
    })
}

/// Take one ended redemption out of `quotes` and give its event.
fn next_finished(
    ledger: &RedemptionLedger,
    supplier: Option<&str>,
    quotes: &Mutex<HashMap<RedemptionId, QuoteId>>,
) -> Option<Event> {
    let mut map = quotes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (id, event) = map
        .iter()
        .find_map(|(id, q)| finished_event(ledger, supplier, id, q.clone()).map(|e| (*id, e)))?;
    map.remove(&id);
    Some(event)
}

#[async_trait]
impl MintPayment for HashrateMelter {
    type Err = Error;

    async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
        let mut custom = HashMap::new();
        custom.insert(
            METHOD.to_string(),
            {
                let mut v = serde_json::json!({ "min_tih": self.min_tih, "max_fallback_pools": MAX_FALLBACK_POOLS });
                // Ehash pools whose work the mine sweeps (see crate::sweep).
                let sweeps = self.sweeper.as_ref().map(|s| s.mints()).unwrap_or_default();
                if !sweeps.is_empty() {
                    v["ehash_sweep"] = serde_json::json!(sweeps);
                }
                // Only listed pools (`HASHU_REDEEM_POOLS`): hosts or host:port.
                if let Some(pools) = self.pools.listed() {
                    v["pools"] = serde_json::json!(pools);
                }
                v.to_string()
            },
        );
        Ok(SettingsResponse {
            unit: TIH.to_string(),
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
        self.check_unit(unit)?;
        let OutgoingPaymentOptions::Custom(custom) = options else {
            return Err(Error::UnsupportedPaymentOption);
        };
        if custom.method != METHOD {
            return Err(Error::UnsupportedPaymentOption);
        }
        let req = self.validated(&custom.request)?;
        if let Some(since) = self
            .rigs
            .as_ref()
            .and_then(|r| r.down_since(self.supplier.as_deref()))
        {
            return Err(Error::Custom(RigsDown::message(since)));
        }
        let floor = self.floor_for(req.amount_tih);
        Ok(PaymentQuoteResponse {
            request_lookup_id: Some(lookup_id(&self.id_for(&custom.request))),
            amount: Amount::new(floor, unit.clone()),
            fee: Amount::new(req.amount_tih - floor, unit.clone()),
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
        self.check_unit(unit)?;
        let OutgoingPaymentOptions::Custom(custom) = options else {
            return Err(Error::UnsupportedPaymentOption);
        };
        if custom.method != METHOD {
            return Err(Error::UnsupportedPaymentOption);
        }
        let req = self.validated(&custom.request)?;
        // cdk passes the quote's fee reserve here: the refundable part. A
        // quote from before the reserve existed has none, so its
        // redemption can't return change.
        let reserve = custom.max_fee_amount.as_ref().map_or(0, |a| a.value());
        let floor = req.amount_tih.saturating_sub(reserve);

        let id = self.id_for(&custom.request);
        if self.ledger.get(&id).is_some() {
            // Already opened (cdk retrying): report where it stands.
            self.track(id, custom.quote_id.clone());
            return self.check_outgoing_payment(&lookup_id(&id)).await;
        }
        let amount_tih = req.amount_tih;
        let sweeper = self.sweeper.as_deref();
        if let (Some(sw), Some(s)) = (&req.ehash_sweep, sweeper) {
            s.opened(id, sw, &req.worker_name);
        }
        self.ledger
            .open(self.open_redemption(req.redemption_swept(id, sweeper).with_floor(floor)))
            .map_err(|e| Error::Custom(e.to_string()))?;
        self.track(id, custom.quote_id.clone());

        Ok(MakePaymentResponse {
            payment_lookup_id: lookup_id(&id),
            payment_proof: None,
            // Pending: proofs stay locked until the redemption completes.
            status: MeltQuoteState::Pending,
            total_spent: Amount::new(amount_tih, unit.clone()),
        })
    }

    async fn wait_payment_event(&self) -> Result<BoxStream<'static, Event>, Self::Err> {
        // One `PaymentSuccessful` per redemption as it ends, so cdk
        // finalizes the melt without anyone checking the quote. The stream
        // never ends (cdk calls `wait_payment_event` again as soon as a
        // stream ends, so an ending stream spins that loop and pins a
        // runtime worker at 100% CPU): between events it waits on the
        // ledger's wake-up.
        let state = (
            self.ledger.clone(),
            self.supplier.clone(),
            self.quotes.clone(),
            self.finished.clone(),
        );
        Ok(Box::pin(stream::unfold(
            state,
            |(ledger, supplier, quotes, finished)| async move {
                loop {
                    if let Some(event) = next_finished(&ledger, supplier.as_deref(), &quotes) {
                        // More may have ended at once: look again first.
                        finished.notify_one();
                        return Some((event, (ledger, supplier, quotes, finished)));
                    }
                    finished.notified().await;
                }
            },
        )))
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
        let id = parse_lookup_id(payment_identifier)?;
        let redemption = self
            .ledger
            .get(&id)
            // Another mint's redemption is not this mint's to report.
            .filter(|r| r.supplier == self.supplier)
            .ok_or_else(|| Error::Custom(format!("unknown redemption {id}")))?;

        let status = match redemption.state {
            RedemptionState::Pending | RedemptionState::Active => MeltQuoteState::Pending,
            RedemptionState::Completed | RedemptionState::Settled => MeltQuoteState::Paid,
        };
        Ok(MakePaymentResponse {
            payment_lookup_id: payment_identifier.clone(),
            payment_proof: None,
            status,
            // Never below the quote amount (the floor): cdk subtracts it.
            total_spent: Amount::new(redemption.spent_tih(), Self::unit()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POOL: &str = "stratum+tcp://pool.example:3333";

    fn melter() -> (HashrateMelter, Arc<RedemptionLedger>) {
        let ledger = Arc::new(RedemptionLedger::new());
        // Small amounts keep the tests readable: floor 1 TiH, as before #90.
        (HashrateMelter::new(ledger.clone()).with_min_tih(1), ledger)
    }

    #[tokio::test]
    async fn pool_allowlist_refuses_unlisted_main_and_backup_pools() {
        let req = |pool: &str, backup: &str| {
            format!(
                r#"{{"pool_url":"{pool}","worker_name":"w","amount_tih":1,"fallback_pools":[{{"pool_url":"{backup}","worker_name":"w"}}]}}"#
            )
        };
        let listed = "stratum+tcp://solo.ckpool.org:3333";
        let (open, _) = melter();
        assert!(open.validated(&req(POOL, POOL)).is_ok());
        let s = open.get_settings().await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&s.custom[METHOD]).unwrap();
        assert!(v.get("pools").is_none());

        let strict = open.with_pool_allowlist(Arc::new(PoolAllowlist::parse("known").unwrap()));
        assert!(strict.validated(&req(listed, listed)).is_ok());
        let e = strict
            .validated(&req(POOL, listed))
            .unwrap_err()
            .to_string();
        assert!(e.contains("doesn't redeem to pool.example"), "{e}");
        // A backup pool is where the rigs go if the main one fails.
        assert!(strict.validated(&req(listed, POOL)).is_err());
        let s = strict.get_settings().await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&s.custom[METHOD]).unwrap();
        assert!(v["pools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "solo.ckpool.org"));
    }

    #[test]
    fn encrypted_pools_only_refuses_plain_tcp() {
        const KEY: &str = "9awtMD5KQgvRUh2yFbjVeT7b6hjipWcAsQHd6wEhgtDT9soosna";
        assert!(is_encrypted_pool_url(
            "stratum+ssl://stratum.braiins.com:3443"
        ));
        assert!(is_encrypted_pool_url(&format!(
            "stratum2+tcp://stratum.braiins.com:3333/{KEY}"
        )));
        assert!(!is_encrypted_pool_url(POOL));
        assert!(!is_encrypted_pool_url("stratum+ssl://no-port"));

        let req = |pool: &str, backup: &str| {
            format!(
                r#"{{"pool_url":"{pool}","worker_name":"w","amount_tih":1,"fallback_pools":[{{"pool_url":"{backup}","worker_name":"w"}}]}}"#
            )
        };
        let tls = "stratum+ssl://stratum.braiins.com:3443";
        let (open, _) = melter();
        assert!(open.validated(&req(POOL, POOL)).is_ok());
        let strict = open.with_encrypted_pools_only(true);
        assert!(strict.validated(&req(tls, tls)).is_ok());
        let e = strict.validated(&req(POOL, tls)).unwrap_err().to_string();
        assert!(e.contains("encrypted"), "{e}");
        // A plain backup pool is refused too: the shares can go there.
        assert!(strict.validated(&req(tls, POOL)).is_err());
    }

    #[test]
    fn default_floor_is_one_pih() {
        assert_eq!(DEFAULT_MIN_TIH, 1_024);
        let m = HashrateMelter::new(Arc::new(RedemptionLedger::new()));
        assert_eq!(m.floor_for(10_000), 1_024);
        assert_eq!(m.floor_for(100), 100);
    }

    /// cdk re-subscribes the moment a payment stream ends, so the melter's
    /// stream has to stay open or the mint's payment loop busy-spins.
    #[tokio::test]
    async fn payment_event_stream_stays_open() {
        use futures::StreamExt;
        let (m, _) = melter();
        let mut events = m.wait_payment_event().await.unwrap();
        let next = tokio::time::timeout(std::time::Duration::from_millis(50), events.next()).await;
        assert!(
            next.is_err(),
            "stream ended or yielded: {:?}",
            next.map(|e| e.is_some())
        );
    }

    async fn next_event(events: &mut BoxStream<'static, Event>) -> Option<Event> {
        use futures::StreamExt;
        tokio::time::timeout(std::time::Duration::from_millis(200), events.next())
            .await
            .ok()
            .flatten()
    }

    fn custom_with(request: String, quote_id: &QuoteId) -> OutgoingPaymentOptions {
        let OutgoingPaymentOptions::Custom(mut c) = custom(request) else {
            unreachable!()
        };
        c.quote_id = quote_id.clone();
        OutgoingPaymentOptions::Custom(c)
    }

    /// A redemption that ends reports payment success for its melt quote,
    /// once, with what it spent; cdk finalizes the melt from that.
    #[tokio::test]
    async fn an_ended_redemption_reports_payment_success() {
        let (m, ledger) = melter();
        let mut events = m.wait_payment_event().await.unwrap();
        let (q1, q2) = (QuoteId::new(), QuoteId::new());
        m.make_payment(&HashrateMelter::unit(), custom_with(request(5), &q1))
            .await
            .unwrap();
        m.make_payment(&HashrateMelter::unit(), custom_with(request(7), &q2))
            .await
            .unwrap();
        // Still running: nothing yet.
        assert!(next_event(&mut events).await.is_none());

        let id1 = redemption_id_for(&request(5));
        ledger.credit_share(&id1, 1e9).unwrap();
        let Some(Event::PaymentSuccessful { quote_id, details }) = next_event(&mut events).await
        else {
            panic!("no payment event");
        };
        assert_eq!(quote_id, q1);
        assert_eq!(details.status, MeltQuoteState::Paid);
        assert_eq!(details.payment_lookup_id, lookup_id(&id1));
        assert_eq!(details.total_spent.value(), 5);

        // Settled before any share: charged its floor, which without a fee
        // reserve is the whole amount.
        ledger.settle(&redemption_id_for(&request(7))).unwrap();
        let Some(Event::PaymentSuccessful { quote_id, details }) = next_event(&mut events).await
        else {
            panic!("no payment event");
        };
        assert_eq!(quote_id, q2);
        assert_eq!(details.total_spent.value(), 7);
        // Each once.
        assert!(next_event(&mut events).await.is_none());

        // cdk retrying an ended melt gets the event again: cdk ignores it
        // for a quote it already finalized.
        m.make_payment(&HashrateMelter::unit(), custom_with(request(5), &q1))
            .await
            .unwrap();
        assert!(matches!(
            next_event(&mut events).await,
            Some(Event::PaymentSuccessful { quote_id, .. }) if quote_id == q1
        ));
    }

    /// Melts pending from before a restart report too, including any whose
    /// redemption ended while the mint was down; another mint's don't.
    #[tokio::test]
    async fn pending_quotes_from_before_a_restart_report_when_they_end() {
        let ledger = Arc::new(RedemptionLedger::new());
        let req = format!(r#"{{"pool_url":"{POOL}","worker_name":"w","amount_tih":2048}}"#);
        let other = req.replace("\"w\"", "\"v\"");
        let quotes = vec![
            melt_quote(METHOD, &req, MeltQuoteState::Pending),
            melt_quote(METHOD, &other, MeltQuoteState::Pending),
            melt_quote(METHOD, &req.replace("\"w\"", "\"x\""), MeltQuoteState::Paid),
            melt_quote("bolt11", &req, MeltQuoteState::Pending),
        ];
        reopen_pending_quotes(&ledger, &quotes);
        // Ended while down.
        ledger.settle(&redemption_id_for(&req)).unwrap();

        let m = HashrateMelter::new(ledger.clone()).with_min_tih(1);
        assert_eq!(m.track_pending_quotes(&quotes), 2);
        let mut events = m.wait_payment_event().await.unwrap();
        assert!(matches!(
            next_event(&mut events).await,
            Some(Event::PaymentSuccessful { quote_id, .. }) if quote_id == quotes[0].id
        ));
        assert!(next_event(&mut events).await.is_none());

        // A supplier's melter never reports the operator's redemptions.
        let alice = HashrateMelter::new(ledger.clone())
            .with_supplier("alice")
            .with_min_tih(1);
        alice.track_pending_quotes(&quotes);
        let mut alice_events = alice.wait_payment_event().await.unwrap();
        ledger.settle(&redemption_id_for(&other)).unwrap();
        assert!(matches!(
            next_event(&mut events).await,
            Some(Event::PaymentSuccessful { quote_id, .. }) if quote_id == quotes[1].id
        ));
        assert!(next_event(&mut alice_events).await.is_none());
    }

    fn request(amount_tih: u64) -> String {
        serde_json::json!({
            "pool_url": POOL,
            "worker_name": "rig1",
            "amount_tih": amount_tih,
        })
        .to_string()
    }

    fn custom(request: String) -> OutgoingPaymentOptions {
        OutgoingPaymentOptions::Custom(Box::new(cdk::cdk_payment::CustomOutgoingPaymentOptions {
            method: METHOD.to_string(),
            request,
            amount: None,
            max_fee_amount: None,
            timeout_secs: None,
            melt_options: None,
            extra_json: None,
            quote_id: cdk::mint::QuoteId::new(),
        }))
    }

    /// cdk keeps checking a pending melt by the quote's lookup id, so the
    /// quote must carry the id of the redemption `make_payment` opens.
    #[tokio::test]
    async fn quote_lookup_id_matches_the_redemption() {
        let (m, ledger) = melter();
        let quote = m
            .get_payment_quote(&HashrateMelter::unit(), custom(request(3)))
            .await
            .unwrap();
        let paid = m
            .make_payment(&HashrateMelter::unit(), custom(request(3)))
            .await
            .unwrap();
        assert_eq!(
            quote.request_lookup_id,
            Some(paid.payment_lookup_id.clone())
        );
        assert_eq!(ledger.active().len(), 1);

        // A retry reports the open redemption instead of failing.
        let again = m
            .make_payment(&HashrateMelter::unit(), custom(request(3)))
            .await
            .unwrap();
        assert_eq!(again.payment_lookup_id, paid.payment_lookup_id);
        assert_eq!(again.status, MeltQuoteState::Pending);
        assert_eq!(ledger.active().len(), 1);
    }

    #[test]
    fn supplier_mints_get_their_own_redemption_ids() {
        let r = request(10);
        let alice = redemption_id_in(Some("alice"), &r);
        assert_eq!(redemption_id_in(None, &r), redemption_id_for(&r));
        assert_ne!(alice, redemption_id_for(&r));
        assert_ne!(alice, redemption_id_in(Some("bob"), &r));
    }

    #[tokio::test]
    async fn supplier_melter_opens_redemptions_for_that_supplier_only() {
        let ledger = Arc::new(RedemptionLedger::new());
        let alice = HashrateMelter::new(ledger.clone())
            .with_min_tih(1)
            .with_supplier("alice");
        let operator = HashrateMelter::new(ledger.clone()).with_min_tih(1);
        let r = request(10);
        let paid = alice
            .make_payment(&HashrateMelter::unit(), with_reserve(r.clone(), 0))
            .await
            .unwrap();
        let id = redemption_id_in(Some("alice"), &r);
        assert_eq!(ledger.get(&id).unwrap().supplier.as_deref(), Some("alice"));
        // The operator's mint neither sees nor reports Alice's redemption.
        assert!(operator
            .check_outgoing_payment(&paid.payment_lookup_id)
            .await
            .is_err());
        assert!(alice
            .check_outgoing_payment(&paid.payment_lookup_id)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn no_quotes_while_the_rigs_are_down() {
        let (m, _) = melter();
        let rigs = RigsDown::new();
        let m = m.with_rigs(rigs.clone());
        assert!(m
            .get_payment_quote(&HashrateMelter::unit(), custom(request(2048)))
            .await
            .is_ok());
        rigs.set(Arc::new(|mint: Option<&str>| mint.is_none().then_some(0)));
        let e = m
            .get_payment_quote(&HashrateMelter::unit(), custom(request(2048)))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("offline since"), "{e}");
    }

    #[test]
    fn nonce_makes_identical_redemptions_distinct() {
        let with = |n: &str| {
            serde_json::json!({
                "pool_url": POOL, "worker_name": "rig1", "amount_tih": 3, "nonce": n,
            })
            .to_string()
        };
        assert!(HashrateRequest::parse(&with("a")).is_ok());
        assert_ne!(redemption_id_for(&with("a")), redemption_id_for(&with("b")));
    }

    #[test]
    fn parse_accepts_well_formed_request() {
        let r = HashrateRequest::parse(&request(3)).unwrap();
        assert_eq!(r.pool_url, POOL);
        assert_eq!(r.worker_name, "rig1");
        assert_eq!(r.amount_tih, 3);
    }

    #[test]
    fn parse_reads_fallback_pools() {
        let req = serde_json::json!({
            "pool_url": POOL, "worker_name": "rig1", "amount_tih": 3,
            "fallback_pools": [
                {"pool_url": "stratum+ssl://backup.example:443", "worker_name": "me.b", "worker_password": "pw"},
                {"pool_url": "stratum+tcp://third.example:3333", "worker_name": "me.c"},
            ],
        })
        .to_string();
        let r = HashrateRequest::parse(&req).unwrap();
        assert_eq!(r.fallback_pools.len(), 2);
        let red = r.redemption(redemption_id_for(&req));
        let pools = red.pools();
        assert_eq!(pools[0].pool_url, POOL);
        assert_eq!(pools[1].pool_url, "stratum+ssl://backup.example:443");
        assert_eq!(pools[1].authorize_password(), "pw");
        assert_eq!(pools[2].authorize_password(), "x");
        // Requests without fallbacks serialize as before.
        let plain = HashrateRequest::parse(&request(3)).unwrap();
        assert!(!serde_json::to_string(&plain).unwrap().contains("fallback"));
    }

    #[test]
    fn parse_rejects_bad_fallback_pools() {
        let with = |pools: serde_json::Value| {
            serde_json::json!({
                "pool_url": POOL, "worker_name": "rig1", "amount_tih": 3,
                "fallback_pools": pools,
            })
            .to_string()
        };
        let ok = serde_json::json!({"pool_url": "stratum+tcp://b:1", "worker_name": "w"});
        assert!(HashrateRequest::parse(&with(serde_json::json!(vec![ok.clone(); 3]))).is_ok());
        assert!(HashrateRequest::parse(&with(serde_json::json!(vec![ok.clone(); 4]))).is_err());
        let http = serde_json::json!([{"pool_url": "https://b", "worker_name": "w"}]);
        assert!(HashrateRequest::parse(&with(http)).is_err());
        let no_worker = serde_json::json!([{"pool_url": "stratum+tcp://b:1", "worker_name": ""}]);
        assert!(HashrateRequest::parse(&with(no_worker)).is_err());
        let extra =
            serde_json::json!([{"pool_url": "stratum+tcp://b:1", "worker_name": "w", "x": 1}]);
        assert!(HashrateRequest::parse(&with(extra)).is_err());
    }

    #[test]
    fn parse_accepts_tls_pool() {
        let tls = r#"{"pool_url":"stratum+ssl://btcssl.f2pool.com:1300","worker_name":"w","amount_tih":1}"#;
        assert!(HashrateRequest::parse(tls).is_ok());
    }

    #[test]
    fn parse_accepts_sv2_pool() {
        // SRI's example authority key; Braiins publishes URLs without a port.
        let key = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72";
        for url in [
            format!("stratum2+tcp://pool.example:3336/{key}"),
            format!("stratum2+tcp://v2.stratum.braiins.com/{key}"),
        ] {
            let req = format!(r#"{{"pool_url":"{url}","worker_name":"w","amount_tih":1}}"#);
            assert!(HashrateRequest::parse(&req).is_ok(), "{url}");
        }
        let req = format!(
            r#"{{"pool_url":"stratum2+tcp://p:0/{key}","worker_name":"w","amount_tih":1}}"#
        );
        assert!(HashrateRequest::parse(&req).is_err());
    }

    #[test]
    fn parse_rejects_bad_requests() {
        // Not JSON.
        assert!(HashrateRequest::parse("pool").is_err());
        // Unknown field.
        let extra = r#"{"pool_url":"stratum+tcp://p:1","worker_name":"w","amount_tih":1,"x":1}"#;
        assert!(HashrateRequest::parse(extra).is_err());
        // Wrong scheme.
        let http = r#"{"pool_url":"https://p","worker_name":"w","amount_tih":1}"#;
        assert!(HashrateRequest::parse(http).is_err());
        // Stratum V2 needs the pool's authority key, and a valid one.
        let sv2 = r#"{"pool_url":"stratum2+tcp://p:3333","worker_name":"w","amount_tih":1}"#;
        assert!(HashrateRequest::parse(sv2).is_err());
        let bad_key =
            r#"{"pool_url":"stratum2+tcp://p:3333/abc","worker_name":"w","amount_tih":1}"#;
        assert!(HashrateRequest::parse(bad_key).is_err());
        // No port, or a path (e.g. an SV2 URL with a key).
        let no_port = r#"{"pool_url":"stratum+tcp://p","worker_name":"w","amount_tih":1}"#;
        assert!(HashrateRequest::parse(no_port).is_err());
        let path = r#"{"pool_url":"stratum+tcp://p:3333/key","worker_name":"w","amount_tih":1}"#;
        assert!(HashrateRequest::parse(path).is_err());
        // Empty worker.
        let no_worker = r#"{"pool_url":"stratum+tcp://p:1","worker_name":"","amount_tih":1}"#;
        assert!(HashrateRequest::parse(no_worker).is_err());
    }

    /// A sweeper that takes `mint.pool.test` only and mines as `sweep.<w>`.
    #[derive(Debug, Default)]
    struct FakeSweeper {
        opened: Mutex<Vec<(RedemptionId, String)>>,
    }

    impl Sweeper for FakeSweeper {
        fn mints(&self) -> Vec<String> {
            vec!["https://mint.pool.test".into()]
        }
        fn check(&self, req: &SweepRequest, _pool: &str, _w: &str) -> Result<(), String> {
            (req.mint == "https://mint.pool.test")
                .then_some(())
                .ok_or_else(|| "not swept".into())
        }
        fn worker(&self, _mint: &str, w: &str) -> Result<String, String> {
            Ok(format!(
                "sweep.{}",
                crate::sweep::worker_suffix(w).unwrap_or("x")
            ))
        }
        fn opened(&self, id: RedemptionId, req: &SweepRequest, _w: &str) {
            self.opened.lock().unwrap().push((id, req.mint.clone()));
        }
    }

    fn sweep_request(mint: &str) -> String {
        let pk = cdk::nuts::SecretKey::generate().public_key().to_hex();
        serde_json::json!({
            "pool_url": POOL, "worker_name": format!("{pk}.rig"), "amount_tih": 3,
            "ehash_sweep": {"mint": mint, "secret": "ab".repeat(32)},
        })
        .to_string()
    }

    #[tokio::test]
    async fn a_sweep_request_mines_as_the_sweepers_worker() {
        let (m, ledger) = melter();
        // Without a sweeper the mine refuses the field.
        assert!(m
            .get_payment_quote(
                &HashrateMelter::unit(),
                custom(sweep_request("https://mint.pool.test"))
            )
            .await
            .is_err());
        let sw = Arc::new(FakeSweeper::default());
        let m = m.with_sweeper(sw.clone());
        let s = m.get_settings().await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&s.custom[METHOD]).unwrap();
        assert_eq!(
            v["ehash_sweep"],
            serde_json::json!(["https://mint.pool.test"])
        );
        assert!(m
            .get_payment_quote(
                &HashrateMelter::unit(),
                custom(sweep_request("https://other.test"))
            )
            .await
            .is_err());
        let req = sweep_request("https://mint.pool.test");
        m.make_payment(&HashrateMelter::unit(), custom(req.clone()))
            .await
            .unwrap();
        let id = redemption_id_for(&req);
        assert_eq!(ledger.get(&id).unwrap().worker_name, "sweep.rig");
        assert_eq!(sw.opened.lock().unwrap().len(), 1);
        // Reopened after a restart, it still mines as the sweeper's worker.
        let r = HashrateRequest::parse(&req).unwrap();
        assert_eq!(
            r.clone()
                .redemption_swept(id, Some(sw.as_ref()))
                .worker_name,
            "sweep.rig"
        );
        assert!(r.redemption(id).worker_name.ends_with(".rig"));
    }

    #[test]
    fn sweep_requests_need_a_key_worker_and_a_hex_secret() {
        let bad_worker = serde_json::json!({
            "pool_url": POOL, "worker_name": "rig", "amount_tih": 3,
            "ehash_sweep": {"mint": "https://m", "secret": "ab".repeat(32)},
        });
        assert!(HashrateRequest::parse(&bad_worker.to_string()).is_err());
        let pk = cdk::nuts::SecretKey::generate().public_key().to_hex();
        let bad_secret = serde_json::json!({
            "pool_url": POOL, "worker_name": format!("{pk}.rig"), "amount_tih": 3,
            "ehash_sweep": {"mint": "https://m", "secret": "zz"},
        });
        assert!(HashrateRequest::parse(&bad_secret.to_string()).is_err());
    }

    #[tokio::test]
    async fn settings_advertise_hashrate_under_custom() {
        let (m, _) = melter();
        let s = m.get_settings().await.unwrap();
        assert_eq!(s.unit, "TiH");
        assert!(s.bolt11.is_none());
        assert!(s.custom.contains_key(METHOD));
    }

    /// The quote amount is the floor and the rest of the redemption is the
    /// fee reserve, so a wallet sends blank outputs for the refundable part.
    #[tokio::test]
    async fn quote_splits_floor_and_refundable_reserve() {
        let (m, _) = melter();
        let q = m
            .get_payment_quote(&HashrateMelter::unit(), custom(request(5)))
            .await
            .unwrap();
        assert_eq!(q.amount, Amount::new(1, HashrateMelter::unit()));
        assert_eq!(q.fee, Amount::new(4, HashrateMelter::unit()));
        assert_eq!(q.state, MeltQuoteState::Unpaid);
        // A higher minimum raises the floor.
        let q = m
            .with_min_tih(3)
            .get_payment_quote(&HashrateMelter::unit(), custom(request(5)))
            .await
            .unwrap();
        assert_eq!(q.amount, Amount::new(3, HashrateMelter::unit()));
        assert_eq!(q.fee, Amount::new(2, HashrateMelter::unit()));
    }

    #[tokio::test]
    async fn quote_enforces_maximum() {
        let (m, _) = melter();
        let m = m.with_max_tih(4);
        assert!(m
            .get_payment_quote(&HashrateMelter::unit(), custom(request(5)))
            .await
            .is_err());
        assert!(m
            .get_payment_quote(&HashrateMelter::unit(), custom(request(4)))
            .await
            .is_ok());
    }

    fn with_reserve(request: String, reserve: u64) -> OutgoingPaymentOptions {
        let OutgoingPaymentOptions::Custom(mut c) = custom(request) else {
            unreachable!()
        };
        c.max_fee_amount = Some(Amount::new(reserve, HashrateMelter::unit()));
        OutgoingPaymentOptions::Custom(c)
    }

    /// cdk hands `make_payment` the quote's fee reserve; the redemption's
    /// floor is what's left. Settling then reports only delivered TiH.
    #[tokio::test]
    async fn settled_redemption_reports_delivered_tih_as_spent() {
        let (m, ledger) = melter();
        let paid = m
            .make_payment(&HashrateMelter::unit(), with_reserve(request(10), 9))
            .await
            .unwrap();
        let id = redemption_id_for(&request(10));
        assert_eq!(ledger.get(&id).unwrap().floor_tih, 1);
        // 2.5 TiH delivered: a difficulty-640 share (640 / 256).
        ledger.credit_share(&id, 640.0).unwrap();
        let check = m
            .check_outgoing_payment(&paid.payment_lookup_id)
            .await
            .unwrap();
        assert_eq!(check.status, MeltQuoteState::Pending);
        ledger.settle(&id).unwrap();
        let check = m
            .check_outgoing_payment(&paid.payment_lookup_id)
            .await
            .unwrap();
        assert_eq!(check.status, MeltQuoteState::Paid);
        assert_eq!(check.total_spent, Amount::new(3, HashrateMelter::unit()));
    }

    /// A quote from before the reserve (no fee) can't return change: its
    /// floor is the whole amount, so a settle charges all of it.
    #[tokio::test]
    async fn redemption_without_reserve_charges_everything() {
        let (m, ledger) = melter();
        let paid = m
            .make_payment(&HashrateMelter::unit(), custom(request(4)))
            .await
            .unwrap();
        let id = redemption_id_for(&request(4));
        assert_eq!(ledger.get(&id).unwrap().floor_tih, 4);
        ledger.settle(&id).unwrap();
        let check = m
            .check_outgoing_payment(&paid.payment_lookup_id)
            .await
            .unwrap();
        assert_eq!(check.status, MeltQuoteState::Paid);
        assert_eq!(check.total_spent, Amount::new(4, HashrateMelter::unit()));
    }

    #[tokio::test]
    async fn quote_enforces_minimum_and_unit() {
        let (m, _) = melter();
        let m = m.with_min_tih(4);
        assert!(m
            .get_payment_quote(&HashrateMelter::unit(), custom(request(3)))
            .await
            .is_err());
        assert!(m
            .get_payment_quote(&CurrencyUnit::Sat, custom(request(5)))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn quote_rejects_other_methods() {
        let (m, _) = melter();
        let other = OutgoingPaymentOptions::Custom(Box::new(
            cdk::cdk_payment::CustomOutgoingPaymentOptions {
                method: "paypal".into(),
                request: request(1),
                amount: None,
                max_fee_amount: None,
                timeout_secs: None,
                melt_options: None,
                extra_json: None,
                quote_id: cdk::mint::QuoteId::new(),
            },
        ));
        assert!(m
            .get_payment_quote(&HashrateMelter::unit(), other)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn melt_opens_pending_redemption_and_completes_on_shares() {
        let (m, ledger) = melter();
        let unit = HashrateMelter::unit();

        let made = m.make_payment(&unit, custom(request(2))).await.unwrap();
        assert_eq!(made.status, MeltQuoteState::Pending);
        assert_eq!(made.total_spent, Amount::new(2, unit.clone()));

        // Still pending on check before any shares.
        let checked = m
            .check_outgoing_payment(&made.payment_lookup_id)
            .await
            .unwrap();
        assert_eq!(checked.status, MeltQuoteState::Pending);

        // The redemption exists in the ledger with the right target.
        let id = parse_lookup_id(&made.payment_lookup_id).unwrap();
        let r = ledger.get(&id).unwrap();
        assert_eq!(r.amount_tih, 2);
        assert_eq!(r.target_hashes, 2 * hashu_core::redemption::HASHES_PER_TIH);
        assert_eq!(r.pool_url, POOL);

        // Credit a share that is not enough, then one that is.
        ledger.credit_share(&id, 1.0).unwrap();
        let mid = m
            .check_outgoing_payment(&made.payment_lookup_id)
            .await
            .unwrap();
        assert_eq!(mid.status, MeltQuoteState::Pending);

        ledger.credit_share(&id, 1e12).unwrap();
        let done = m
            .check_outgoing_payment(&made.payment_lookup_id)
            .await
            .unwrap();
        assert_eq!(done.status, MeltQuoteState::Paid);
        assert_eq!(done.total_spent, Amount::new(2, unit));
    }

    #[tokio::test]
    async fn check_rejects_unknown_or_malformed_ids() {
        let (m, _) = melter();
        let unknown = lookup_id(&RedemptionId::from_bytes([9; 16]));
        assert!(m.check_outgoing_payment(&unknown).await.is_err());
        let bad = PaymentIdentifier::CustomId("not-hex".into());
        assert!(m.check_outgoing_payment(&bad).await.is_err());
        let short = PaymentIdentifier::CustomId("ab".into());
        assert!(m.check_outgoing_payment(&short).await.is_err());
    }

    #[tokio::test]
    async fn cdk_builder_registers_hashrate_as_custom_melt_method() {
        use cdk::mint::{MintBuilder, MintMeltLimits, UnitConfig};
        use cdk::nuts::PaymentMethod;

        let localstore = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore);
        builder
            .configure_unit(
                HashrateMelter::unit(),
                UnitConfig {
                    amounts: vec![1, 2, 4, 8, 16, 32],
                    input_fee_ppk: 0,
                },
            )
            .unwrap();

        let (melter, _) = melter();
        builder
            .add_payment_processor(
                HashrateMelter::unit(),
                PaymentMethod::Custom(METHOD.to_string()),
                MintMeltLimits::new(1, 1000),
                Arc::new(melter),
            )
            .await
            .unwrap();

        // cdk accepted the backend: NUT-04 and NUT-05 both advertise it.
        let info = builder.current_mint_info();
        let method = PaymentMethod::Custom(METHOD.to_string());
        assert!(info.nuts.nut04.methods.iter().any(|m| m.method == method));
        assert!(info.nuts.nut05.methods.iter().any(|m| m.method == method));
    }

    #[test]
    fn unit_matches_what_cdk_deserialises() {
        // cdk serialises units lowercase, so any unit that crossed the wire
        // or the database comes back as `tih`.
        let json = serde_json::to_string(&HashrateMelter::unit()).unwrap();
        assert_eq!(json, "\"tih\"");
        let roundtrip: CurrencyUnit = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, HashrateMelter::unit());
    }

    #[tokio::test]
    async fn incoming_side_is_unsupported() {
        let (m, _) = melter();
        assert!(!m.is_payment_event_stream_active());
        assert!(m
            .check_incoming_payment_status(&PaymentIdentifier::CustomId("x".into()))
            .await
            .unwrap()
            .is_empty());
        let b12 = IncomingPaymentOptions::Bolt12(Box::default());
        assert!(m.create_incoming_payment_request(b12).await.is_err());
    }

    fn melt_quote(method: &str, request: &str, state: MeltQuoteState) -> cdk::mint::MeltQuote {
        let unit = crate::payment::tih_unit();
        let mut q = cdk::mint::MeltQuote::new(
            None,
            // cdk doesn't re-export the request type; serde names it.
            serde_json::from_value(
                serde_json::json!({ "Custom": { "method": method, "request": request } }),
            )
            .unwrap(),
            unit.clone(),
            Amount::new(2048, unit.clone()),
            Amount::new(24, unit),
            u64::MAX,
            None,
            None,
            cdk::nuts::PaymentMethod::Custom(method.into()),
            None,
            None,
        );
        q.state = state;
        q
    }

    /// A pending hashrate melt missing from the ledger is opened again
    /// (once, with the fee taken off its floor); anything else is left.
    #[test]
    fn pending_quotes_missing_from_the_ledger_are_reopened() {
        let ledger = RedemptionLedger::new();
        let good = format!(r#"{{"pool_url":"{POOL}","worker_name":"w","amount_tih":2048}}"#);
        let quotes = vec![
            melt_quote(METHOD, &good, MeltQuoteState::Pending),
            melt_quote(
                METHOD,
                &good.replace("\"w\"", "\"x\""),
                MeltQuoteState::Paid,
            ),
            melt_quote(
                "bolt11",
                &good.replace("\"w\"", "\"y\""),
                MeltQuoteState::Pending,
            ),
            melt_quote(METHOD, "not json", MeltQuoteState::Pending),
        ];
        let ids = reopen_pending_quotes(&ledger, &quotes);
        assert_eq!(ids, vec![redemption_id_in(None, &good)]);
        let r = ledger.get(&ids[0]).unwrap();
        assert_eq!(r.worker_name, "w");
        // Already in the ledger: nothing more.
        assert!(reopen_pending_quotes(&ledger, &quotes).is_empty());
        // A supplier's quote gets its own id and keeps the supplier.
        let ids = reopen_pending_quotes_in(Some("alice"), &ledger, &quotes[..1]);
        assert_eq!(ids, vec![redemption_id_in(Some("alice"), &good)]);
    }
}
