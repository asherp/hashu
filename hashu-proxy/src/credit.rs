//! Crediting accepted shares to the redemption ledger. ARCHITECTURE.md §4.3.
//!
//! Every share the upstream pool accepts is worth `difficulty × 2^32`
//! hashes. When the connection that submitted it was serving a redemption
//! (its upstream is the redeemer's pool), those hashes are credited to
//! that redemption in the shared [`RedemptionLedger`]. Shares sent to the
//! operator's default pool are not credited.
//!
//! Which redemption a connection is serving is decided by the pool
//! routing controller (§4.6) through the [`RedemptionBinding`] trait. The
//! binding is sampled when `mining.submit` goes out and used when the pool
//! acks it, so an ack that arrives after a switch still credits the
//! redemption the share was actually mined for.
//!
//! Each credited share is also appended to the redemption's share
//! commitment tree ([`crate::audit::ShareAudit`]), so the root covers
//! exactly the work that filled it.
//!
//! When a credit crosses a redemption's target, [`ShareCrediter`] sends
//! that redemption's id once on a broadcast channel, so the router can
//! move hashrate back to the default pool.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hashu_core::redemption::{
    hashes_for_difficulty, CreditOutcome, LedgerError, RedemptionId, RedemptionLedger,
};
use tokio::sync::broadcast;

use crate::audit::{ShareAudit, ShareTiming};
use crate::deliveries::MinerDeliveries;
use crate::reliability::ReliabilityRecorder;
use crate::ProxyMetrics;

/// Listener-assigned id of one accepted miner connection. Unique for the
/// life of the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnectionId(pub u64);

impl ConnectionId {
    /// Next process-wide id. Ids start at 1.
    pub fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl std::fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "conn-{}", self.0)
    }
}

/// Tells the proxy which redemption, if any, a connection's upstream is
/// serving right now. `None` means the default pool: nothing is credited.
/// Implemented by the routing controller.
pub trait RedemptionBinding: Send + Sync {
    fn current(&self, conn: ConnectionId) -> Option<RedemptionId>;

    /// An accepted share of bdiff `difficulty` from `conn`, on any route
    /// (the default pool included). The router uses it for each rig's
    /// hashrate estimate and, for a share sent for a redemption
    /// (`bound_to`), its supplier tally; the default does nothing.
    fn observe_share(
        &self,
        _conn: ConnectionId,
        _difficulty: f64,
        _bound_to: Option<RedemptionId>,
    ) {
    }

    /// The rig's estimated hashrate (hashes per second), once known. Sent
    /// with each credited share so the wallet can time it: the expected
    /// time for this rig to find a share of its difficulty.
    fn hashrate_of(&self, _conn: ConnectionId) -> Option<f64> {
        None
    }

    /// The miner behind `conn` (its supplier key), once known. Credited
    /// shares count as that miner's delivered work (see
    /// [`crate::deliveries`]).
    fn miner_of(&self, _conn: ConnectionId) -> Option<String> {
        None
    }
}

/// The simplest binding: every connection serves the same redemption (or
/// none). Useful for a single-miner demo and for tests.
#[derive(Debug, Default)]
pub struct StaticBinding(Mutex<Option<RedemptionId>>);

impl StaticBinding {
    pub fn new(id: Option<RedemptionId>) -> Self {
        Self(Mutex::new(id))
    }

    pub fn set(&self, id: Option<RedemptionId>) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = id;
    }
}

impl RedemptionBinding for StaticBinding {
    fn current(&self, _conn: ConnectionId) -> Option<RedemptionId> {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Default difficulty assumed for a share submitted before any
/// `mining.set_difficulty` (Stratum V1's implicit starting difficulty).
pub const DEFAULT_SHARE_DIFFICULTY: f64 = 1.0;

/// Capacity of the completion channel. Completions are rare (one per
/// redemption), so a slow subscriber only lags in extreme cases.
const COMPLETION_CHANNEL_CAPACITY: usize = 64;

/// Credits accepted shares to the ledger and announces completions.
#[derive(Debug)]
pub struct ShareCrediter {
    ledger: Arc<RedemptionLedger>,
    audit: Arc<ShareAudit>,
    reliability: Option<Arc<ReliabilityRecorder>>,
    deliveries: Option<Arc<MinerDeliveries>>,
    completions: broadcast::Sender<RedemptionId>,
    /// Held while a share is credited and journaled, so the journal (and
    /// the stream) sees shares in the order they were credited: seq,
    /// delivered totals and credit times always agree.
    order: Mutex<()>,
}

/// PoW evidence for one accepted share, as it enters the commitment tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareEvidence {
    /// The reconstructed 80-byte block header.
    pub preimage: Vec<u8>,
    pub target_bits: u32,
    pub ntime: u32,
    /// When the share was sent on to the pool, ms since the Unix epoch.
    pub sent_ms: Option<u64>,
    /// The rig's estimated hashrate when it was credited, hashes/s.
    pub rig_hashrate_hs: Option<u64>,
}

impl ShareCrediter {
    pub fn new(ledger: Arc<RedemptionLedger>) -> Self {
        Self::with_audit(ledger, Arc::new(ShareAudit::new()))
    }

    /// Like [`Self::new`], with a caller-built (e.g. persistent) audit.
    pub fn with_audit(ledger: Arc<RedemptionLedger>, audit: Arc<ShareAudit>) -> Self {
        let (completions, _) = broadcast::channel(COMPLETION_CHANNEL_CAPACITY);
        Self {
            ledger,
            audit,
            reliability: None,
            deliveries: None,
            completions,
            order: Mutex::new(()),
        }
    }

    /// Also offer every credited share to the mint reliability record.
    pub fn with_reliability(mut self, recorder: Arc<ReliabilityRecorder>) -> Self {
        self.reliability = Some(recorder);
        self
    }

    /// Also count every credited share as its miner's delivered work.
    pub fn with_deliveries(mut self, deliveries: Arc<MinerDeliveries>) -> Self {
        self.deliveries = Some(deliveries);
        self
    }

    pub fn ledger(&self) -> &Arc<RedemptionLedger> {
        &self.ledger
    }

    /// Per-redemption share commitment trees filled by
    /// [`Self::credit_with_evidence`].
    pub fn audit(&self) -> &Arc<ShareAudit> {
        &self.audit
    }

    /// Credit one accepted share and, if the ledger counted it, append its
    /// evidence to the redemption's commitment tree. Shares arriving after
    /// completion or settle are ignored by the ledger and kept out of the tree.
    pub fn credit_with_evidence(
        &self,
        id: &RedemptionId,
        difficulty: f64,
        evidence: ShareEvidence,
    ) -> Result<CreditOutcome, LedgerError> {
        self.credit_with_evidence_on(id, None, difficulty, evidence)
    }

    /// Like [`Self::credit_with_evidence`], for a share sent to pool
    /// `pool` of the redemption (index into its pools; `None`: the one it
    /// is being served on).
    pub fn credit_with_evidence_on(
        &self,
        id: &RedemptionId,
        pool: Option<usize>,
        difficulty: f64,
        evidence: ShareEvidence,
    ) -> Result<CreditOutcome, LedgerError> {
        self.credit_with_evidence_by(id, pool, None, difficulty, evidence)
    }

    /// Like [`Self::credit_with_evidence_on`], for a share mined by
    /// `miner` (see [`Self::with_deliveries`]).
    pub fn credit_with_evidence_by(
        &self,
        id: &RedemptionId,
        pool: Option<usize>,
        miner: Option<&str>,
        difficulty: f64,
        evidence: ShareEvidence,
    ) -> Result<CreditOutcome, LedgerError> {
        let _order = self
            .order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let outcome = self.credit_on(id, pool, difficulty)?;
        // Unpaid work on a primed key (the mine's cost, in the ledger's
        // journal) and shares after the end fill nothing.
        let ignored = outcome.unpaid || (outcome.state.is_finished() && !outcome.newly_completed);
        if !ignored {
            if let (Some(d), Some(m)) = (&self.deliveries, miner) {
                d.record(m, *id, hashes_for_difficulty(difficulty));
            }
            if let Some(r) = &self.reliability {
                let mint = self
                    .ledger
                    .get(id)
                    .and_then(|r| r.supplier)
                    .unwrap_or_default();
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or_default();
                r.record(&mint, now, difficulty, &evidence.preimage);
            }
            self.audit.append_credited_with(
                *id,
                evidence.preimage,
                evidence.target_bits,
                evidence.ntime,
                Some(outcome.accumulated_hashes),
                ShareTiming {
                    sent_ms: evidence.sent_ms,
                    rig_hashrate_hs: evidence.rig_hashrate_hs,
                },
            );
            if outcome.newly_completed {
                // No more leaves will come: free its tree (it stays in the
                // journal).
                self.audit.evict(id);
            }
        }
        Ok(outcome)
    }

    /// Evict the trees of finished (completed or settled) redemptions from
    /// memory; they are rebuilt from the journal when asked for. Returns
    /// how many were evicted.
    pub fn evict_finished(&self) -> usize {
        self.audit
            .live_ids()
            .into_iter()
            .filter(|id| self.ledger.get(id).is_some_and(|r| r.is_finished()))
            .filter(|id| self.audit.evict(id))
            .count()
    }

    /// Receive each redemption id once, when its target is reached.
    pub fn subscribe_completions(&self) -> broadcast::Receiver<RedemptionId> {
        self.completions.subscribe()
    }

    /// Credit one accepted share at bdiff `difficulty` to `id`.
    pub fn credit(&self, id: &RedemptionId, difficulty: f64) -> Result<CreditOutcome, LedgerError> {
        self.credit_on(id, None, difficulty)
    }

    /// Credit one accepted share sent to pool `pool` of `id`.
    pub fn credit_on(
        &self,
        id: &RedemptionId,
        pool: Option<usize>,
        difficulty: f64,
    ) -> Result<CreditOutcome, LedgerError> {
        let outcome = self.ledger.credit_share_on(id, difficulty, pool)?;
        if outcome.newly_completed {
            tracing::info!(redemption = %id, hashes = %outcome.accumulated_hashes, "redemption completed");
            // No subscribers is fine: the ledger still records completion
            // and the melt check observes it.
            let _ = self.completions.send(*id);
        }
        Ok(outcome)
    }
}

/// What a connection needs to credit its accepted shares.
#[derive(Clone)]
pub struct CreditContext {
    pub crediter: Arc<ShareCrediter>,
    pub binding: Arc<dyn RedemptionBinding>,
}

impl CreditContext {
    pub fn new(crediter: Arc<ShareCrediter>, binding: Arc<dyn RedemptionBinding>) -> Self {
        Self { crediter, binding }
    }

    /// Credit an accepted share that was submitted while `bound_to` was
    /// the connection's redemption. Updates metrics; never fails the
    /// connection.
    #[cfg(test)]
    pub(crate) fn credit_accepted(
        &self,
        conn: ConnectionId,
        bound_to: Option<RedemptionId>,
        difficulty: Option<f64>,
        evidence: ShareEvidence,
        metrics: &ProxyMetrics,
    ) {
        self.credit_accepted_on(conn, bound_to, None, difficulty, evidence, metrics)
    }

    /// Like [`Self::credit_accepted`], for a share sent to pool `pool`
    /// (index into the redemption's pools; `None`: whichever it is being
    /// served on).
    pub(crate) fn credit_accepted_on(
        &self,
        conn: ConnectionId,
        bound_to: Option<RedemptionId>,
        pool: Option<usize>,
        difficulty: Option<f64>,
        evidence: ShareEvidence,
        metrics: &ProxyMetrics,
    ) {
        let difficulty = difficulty.unwrap_or(DEFAULT_SHARE_DIFFICULTY);
        self.binding.observe_share(conn, difficulty, bound_to);
        let mut evidence = evidence;
        evidence.rig_hashrate_hs = self
            .binding
            .hashrate_of(conn)
            .filter(|h| h.is_finite() && *h >= 1.0)
            .map(|h| h.round() as u64);
        let Some(id) = bound_to else {
            return;
        };
        let miner = self.binding.miner_of(conn);
        match self.crediter.credit_with_evidence_by(
            &id,
            pool,
            miner.as_deref(),
            difficulty,
            evidence,
        ) {
            Ok(outcome) if outcome.unpaid => {
                tracing::debug!(%conn, redemption = %id, difficulty, "share to a key being primed: the mine's");
            }
            Ok(outcome) => {
                metrics.shares_credited.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    %conn,
                    redemption = %id,
                    difficulty,
                    accumulated = %outcome.accumulated_hashes,
                    target = %outcome.target_hashes,
                    "share credited",
                );
            }
            Err(e) => {
                tracing::warn!(%conn, redemption = %id, error = %e, "share not credited");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashu_core::redemption::{Redemption, RedemptionState, HASHES_PER_DIFF_ONE};

    fn id(n: u8) -> RedemptionId {
        RedemptionId::from_bytes([n; 16])
    }

    fn ev() -> ShareEvidence {
        ShareEvidence {
            preimage: vec![0xab; 80],
            target_bits: 0x1d00_ffff,
            ntime: 0,
            sent_ms: Some(1),
            rig_hashrate_hs: None,
        }
    }

    fn ctx_with(redemption: RedemptionId, tih: u64) -> (CreditContext, Arc<StaticBinding>) {
        let ledger = Arc::new(RedemptionLedger::new());
        ledger
            .open(Redemption::new(redemption, tih, "p".into(), "w".into()))
            .unwrap();
        let binding = Arc::new(StaticBinding::default());
        let ctx = CreditContext::new(Arc::new(ShareCrediter::new(ledger)), binding.clone());
        (ctx, binding)
    }

    #[test]
    fn credited_shares_reach_the_reliability_record_of_their_mint() {
        let ledger = Arc::new(RedemptionLedger::new());
        ledger
            .open(Redemption::new(id(1), 1, "p".into(), "w".into()))
            .unwrap();
        ledger
            .open(
                Redemption::new(id(2), 1, "p".into(), "w".into())
                    .with_supplier(Some("acme".into())),
            )
            .unwrap();
        let recorder = Arc::new(ReliabilityRecorder::new());
        let c = ShareCrediter::new(ledger).with_reliability(recorder.clone());
        c.credit_with_evidence(&id(1), 8.0, ev()).unwrap();
        c.credit_with_evidence(&id(2), 2.0, ev()).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let hour = now - now % 3600;
        let peek = |mint: &str| {
            recorder
                .peek(mint, hour)
                .or_else(|| recorder.peek(mint, hour + 3600))
                .unwrap()
        };
        assert_eq!((peek("").shares, peek("").difficulty), (1, 8.0));
        assert_eq!((peek("acme").shares, peek("acme").difficulty), (1, 2.0));
        assert_eq!(c.audit().head(&id(1)).leaf_count, 1);
    }

    #[test]
    fn a_static_binding_serves_its_redemption() {
        let ledger = Arc::new(RedemptionLedger::new());
        ledger
            .open(Redemption::new(id(3), 1, "p".into(), "w".into()))
            .unwrap();
        let b = StaticBinding::new(Some(id(3)));
        let c = ShareCrediter::new(ledger);
        let out = c.credit(&id(3), 4.0).unwrap();
        assert!(!out.newly_completed);
        assert_eq!(
            c.ledger().get(&id(3)).unwrap().accumulated_hashes,
            4 * HASHES_PER_DIFF_ONE
        );
        assert_eq!(b.current(ConnectionId(1)), Some(id(3)));
    }

    #[test]
    fn connection_ids_are_unique() {
        assert_ne!(ConnectionId::next(), ConnectionId::next());
    }

    #[test]
    fn unbound_share_is_not_credited() {
        let (ctx, _) = ctx_with(id(1), 1);
        let m = ProxyMetrics::default();
        ctx.credit_accepted(ConnectionId(1), None, Some(1.0), ev(), &m);
        assert_eq!(m.snapshot().shares_credited, 0);
        let r = ctx.crediter.ledger().get(&id(1)).unwrap();
        assert_eq!(r.accumulated_hashes, 0);
        assert_eq!(ctx.crediter.audit().head(&id(1)).leaf_count, 0);
    }

    #[test]
    fn bound_share_credits_difficulty_times_2_32() {
        let (ctx, _) = ctx_with(id(1), 1);
        let m = ProxyMetrics::default();
        ctx.credit_accepted(ConnectionId(1), Some(id(1)), Some(8.0), ev(), &m);
        assert_eq!(m.snapshot().shares_credited, 1);
        let r = ctx.crediter.ledger().get(&id(1)).unwrap();
        assert_eq!(r.accumulated_hashes, 8 * HASHES_PER_DIFF_ONE);
        assert_eq!(r.state, RedemptionState::Active);
    }

    #[test]
    fn share_counts_for_the_pool_its_leg_was_on() {
        use hashu_core::redemption::PoolTarget;
        let ledger = Arc::new(RedemptionLedger::new());
        ledger
            .open(
                Redemption::new(id(1), 1, "p".into(), "w".into()).with_fallbacks(vec![
                    PoolTarget {
                        pool_url: "q".into(),
                        worker_name: "v".into(),
                        worker_password: None,
                    },
                ]),
            )
            .unwrap();
        let ctx = CreditContext::new(
            Arc::new(ShareCrediter::new(ledger)),
            Arc::new(StaticBinding::default()),
        );
        let m = ProxyMetrics::default();
        ctx.credit_accepted_on(ConnectionId(1), Some(id(1)), Some(1), Some(8.0), ev(), &m);
        ctx.credit_accepted_on(ConnectionId(1), Some(id(1)), Some(0), Some(2.0), ev(), &m);
        let r = ctx.crediter.ledger().get(&id(1)).unwrap();
        let got: Vec<_> = r
            .pool_hashes
            .iter()
            .map(|p| (p.pool_url.as_str(), p.hashes))
            .collect();
        assert_eq!(
            got,
            vec![
                ("q", 8 * HASHES_PER_DIFF_ONE),
                ("p", 2 * HASHES_PER_DIFF_ONE)
            ]
        );
    }

    /// A binding that knows each rig's hashrate.
    struct RatedBinding(Option<f64>);
    impl RedemptionBinding for RatedBinding {
        fn current(&self, _conn: ConnectionId) -> Option<RedemptionId> {
            Some(id(1))
        }
        fn hashrate_of(&self, _conn: ConnectionId) -> Option<f64> {
            self.0
        }
    }

    #[test]
    fn each_credited_share_carries_its_rigs_hashrate() {
        for (rate, want) in [
            (Some(14.4e12), Some(14_400_000_000_000)),
            (Some(f64::NAN), None),
            (Some(0.2), None),
            (None, None),
        ] {
            let (ctx, _) = ctx_with(id(1), 1);
            let ctx = CreditContext::new(ctx.crediter, Arc::new(RatedBinding(rate)));
            let m = ProxyMetrics::default();
            ctx.credit_accepted(ConnectionId(1), Some(id(1)), Some(1.0), ev(), &m);
            let page = ctx.crediter.audit().page(&id(1), 0, 1);
            assert_eq!(page.info[0].rig_hashrate_hs, want, "{rate:?}");
        }
        // The default binding knows no rates.
        assert_eq!(StaticBinding::default().hashrate_of(ConnectionId(1)), None);
    }

    #[test]
    fn shares_credited_at_once_are_journaled_in_credit_order() {
        let (ctx, _) = ctx_with(id(1), 1_000_000);
        let c = ctx.crediter.clone();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let c = c.clone();
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        c.credit_with_evidence(&id(1), 1.0, ev()).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let page = c.audit().page(&id(1), 0, 400);
        let filled: Vec<u128> = page.info.iter().map(|i| i.filled_hashes.unwrap()).collect();
        assert_eq!(filled.len(), 400);
        // Each share's delivered total is one share more than the last.
        for (n, f) in filled.iter().enumerate() {
            assert_eq!(*f, (n as u128 + 1) * HASHES_PER_DIFF_ONE);
        }
    }

    struct MinerBinding;

    impl RedemptionBinding for MinerBinding {
        fn current(&self, _conn: ConnectionId) -> Option<RedemptionId> {
            None
        }

        fn miner_of(&self, conn: ConnectionId) -> Option<String> {
            (conn.0 == 1).then(|| "alice".to_string())
        }
    }

    #[test]
    fn credited_shares_count_as_their_miners_delivered_work() {
        let (ctx, _) = ctx_with(id(1), 1);
        let deliveries = Arc::new(MinerDeliveries::new());
        let ledger = ctx.crediter.ledger().clone();
        let crediter = Arc::new(ShareCrediter::new(ledger).with_deliveries(deliveries.clone()));
        let ctx = CreditContext::new(crediter, Arc::new(MinerBinding));
        let m = ProxyMetrics::default();
        // 1 TiH is 256 diff-1 shares: 255 leave it open.
        ctx.credit_accepted(ConnectionId(1), Some(id(1)), Some(200.0), ev(), &m);
        // A rig with no known miner counts for nobody.
        ctx.credit_accepted(ConnectionId(2), Some(id(1)), Some(55.0), ev(), &m);
        // Shares for the default pool are not deliveries.
        ctx.credit_accepted(ConnectionId(1), None, Some(5.0), ev(), &m);
        assert_eq!(
            deliveries.delivered("alice", &id(1)),
            200 * HASHES_PER_DIFF_ONE
        );
        // The share that completes it counts, overshoot included.
        ctx.credit_accepted(ConnectionId(1), Some(id(1)), Some(10.0), ev(), &m);
        assert_eq!(
            deliveries.delivered("alice", &id(1)),
            210 * HASHES_PER_DIFF_ONE
        );
        // Shares after completion count for nobody.
        ctx.credit_accepted(ConnectionId(1), Some(id(1)), Some(10.0), ev(), &m);
        assert_eq!(
            deliveries.delivered("alice", &id(1)),
            210 * HASHES_PER_DIFF_ONE
        );
        // The default binding knows no miners.
        assert_eq!(StaticBinding::default().miner_of(ConnectionId(1)), None);
    }

    #[test]
    fn missing_difficulty_defaults_to_one() {
        let (ctx, _) = ctx_with(id(1), 1);
        let m = ProxyMetrics::default();
        ctx.credit_accepted(ConnectionId(1), Some(id(1)), None, ev(), &m);
        let r = ctx.crediter.ledger().get(&id(1)).unwrap();
        assert_eq!(r.accumulated_hashes, HASHES_PER_DIFF_ONE);
    }

    #[test]
    fn unknown_redemption_is_logged_not_counted() {
        let (ctx, _) = ctx_with(id(1), 1);
        let m = ProxyMetrics::default();
        ctx.credit_accepted(ConnectionId(1), Some(id(9)), Some(1.0), ev(), &m);
        assert_eq!(m.snapshot().shares_credited, 0);
    }

    #[test]
    fn completion_is_broadcast_once() {
        let (ctx, _) = ctx_with(id(2), 1);
        let mut rx = ctx.crediter.subscribe_completions();
        let m = ProxyMetrics::default();
        // 1 TiH = 2^40 hashes = 256 × 2^32. Two diff-200 shares cross the
        // target on the second one.
        ctx.credit_accepted(ConnectionId(1), Some(id(2)), Some(200.0), ev(), &m);
        assert!(rx.try_recv().is_err());
        ctx.credit_accepted(ConnectionId(1), Some(id(2)), Some(200.0), ev(), &m);
        assert_eq!(rx.try_recv().unwrap(), id(2));
        ctx.credit_accepted(ConnectionId(1), Some(id(2)), Some(200.0), ev(), &m);
        assert!(rx.try_recv().is_err());
        assert!(ctx.crediter.ledger().get(&id(2)).unwrap().is_complete());
        // The share after completion is not in the tree.
        assert_eq!(ctx.crediter.audit().head(&id(2)).leaf_count, 2);
    }

    #[test]
    fn static_binding_set_and_clear() {
        let b = StaticBinding::default();
        assert_eq!(b.current(ConnectionId(1)), None);
        b.set(Some(id(3)));
        assert_eq!(b.current(ConnectionId(7)), Some(id(3)));
        b.set(None);
        assert_eq!(b.current(ConnectionId(1)), None);
    }
}
