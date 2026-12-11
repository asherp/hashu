//! Per-redemption share commitment trees. ARCHITECTURE.md §4.7.2.
//!
//! Every share credited to a redemption is also appended, as a
//! [`ShareLeaf`], to that redemption's append-only Merkle tree. Leaves from
//! every miner connection serving the redemption land in one tree, in
//! credit order, with a per-redemption `seq`. The root commits to exactly
//! the work that filled the redemption, and [`ShareAudit::proof`] gives an
//! RFC 6962 inclusion proof for any leaf, together with the leaf's
//! contents so the redeemer can re-derive and re-hash it.
//!
//! Leaves carry PoW evidence only (block header, target, ntime, seq): no
//! pool URL or worker name. Next to each leaf (outside the tree) the audit
//! keeps when it was credited and the redemption's delivered hashes right
//! after it, so a wallet can replay its shares as they came.
//!
//! Shares the pool rejected are journaled too, with the pool's reason, in
//! their own per-redemption list (their own `seq`). They never enter the
//! tree and are never credited; they are kept so the redeemer's wallet can
//! see them.
//!
//! Kept in memory, and, when built with [`ShareAudit::persistent`],
//! journaled to disk one share per line so the trees survive a restart
//! alongside the ledger.
//!
//! A finished redemption's tree can be [evicted](ShareAudit::evict): only
//! its counts stay in memory, and [`ShareAudit::head`] and
//! [`ShareAudit::proof`] rebuild it from the journal on request. Without
//! this, memory grew with every share ever credited.
//!
//! Every appended or rejected share is also published to
//! [`ShareAudit::subscribe`], so the wallet that redeemed can be streamed
//! its shares as they are mined.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Mutex;

use hashu_core::journal::Journal;
use hashu_core::redemption::RedemptionId;
use hashu_core::share::{Hash, InclusionProof, MerkleTree, ShareLeaf};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// Share events buffered per subscriber before it lags (and then catches
/// up from [`ShareAudit::page`] and [`ShareAudit::rejected_page`]).
pub const SHARE_EVENTS_BUFFER: usize = 1024;

/// What the audit knows about a credited share beyond its leaf.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeafInfo {
    /// When it was credited, ms since the Unix epoch (`None` for shares
    /// journaled before this was recorded).
    pub credited_ms: Option<u64>,
    /// The redemption's delivered hashes right after it, when known.
    pub filled_hashes: Option<u128>,
    /// When it was sent on to the pool, ms since the Unix epoch (`None`
    /// when not recorded). Always at or before `credited_ms`.
    pub sent_ms: Option<u64>,
    /// The rig's estimated hashrate when it was credited, hashes/s (`None`
    /// until the rig has enough shares, or when not recorded).
    pub rig_hashrate_hs: Option<u64>,
}

/// When a credited share was sent, and how fast its rig was going.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShareTiming {
    pub sent_ms: Option<u64>,
    pub rig_hashrate_hs: Option<u64>,
}

/// A share the pool refused for a redemption.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedShare {
    /// 0, 1, 2, … per redemption, separate from the tree's `seq`.
    pub seq: u64,
    /// The 80-byte header, or empty when the proxy no longer knew the job.
    pub header: Vec<u8>,
    pub target_bits: u32,
    pub ntime: u32,
    /// When the pool's answer came, ms since the Unix epoch.
    pub at_ms: u64,
    /// The pool's error message.
    pub reason: Option<String>,
}

/// What happened to one share, for live subscribers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareKind {
    Accepted { leaf: ShareLeaf, info: LeafInfo },
    Rejected(RejectedShare),
}

/// One share as it was journaled, for live subscribers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareEvent {
    pub id: RedemptionId,
    pub kind: ShareKind,
}

/// One redemption's tree plus the shares behind it.
#[derive(Debug, Default)]
struct RedemptionTree {
    tree: MerkleTree,
    leaves: Vec<ShareLeaf>,
    /// Parallel to `leaves`.
    info: Vec<LeafInfo>,
    rejected: Vec<RejectedShare>,
}

/// Current root of one redemption's tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeHead {
    /// `None` until the first leaf is appended.
    pub root: Option<Hash>,
    pub leaf_count: u64,
}

/// Inclusion proof for one leaf against the current root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeafProof {
    pub leaf: ShareLeaf,
    pub leaf_hash: Hash,
    pub root: Hash,
    pub proof: InclusionProof,
}

/// A run of one redemption's leaves, with the root and leaf count of the
/// whole tree they were read from (one snapshot, so a wallet that has
/// every leaf up to `leaf_count` can rebuild `root` exactly).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeafPage {
    pub root: Option<Hash>,
    pub leaf_count: u64,
    /// Leaves `from..from + leaves.len()`, in `seq` order.
    pub leaves: Vec<ShareLeaf>,
    /// Parallel to `leaves`.
    pub info: Vec<LeafInfo>,
}

/// A run of one redemption's rejected shares and how many it has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RejectedPage {
    pub count: u64,
    pub shares: Vec<RejectedShare>,
}

/// One journaled share. `seq` is implied by line order per redemption
/// (separately for accepted and rejected shares).
#[derive(Debug, Serialize, Deserialize)]
struct LeafRecord {
    id: RedemptionId,
    /// Hex (empty for a rejected share whose header is unknown).
    preimage: String,
    target_bits: u32,
    ntime: u32,
    /// Credit (or rejection) time, ms since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at_ms: Option<u64>,
    /// Delivered hashes after it, decimal (u128 doesn't fit a JSON number
    /// every reader takes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filled: Option<String>,
    /// When it was sent on to the pool, ms since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sent_ms: Option<u64>,
    /// The rig's hashrate when credited, hashes/s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rig_hs: Option<u64>,
    /// Present on a rejected share: the pool's reason ("" when none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rejected: Option<String>,
}

impl LeafRecord {
    /// Puts this record into `t`.
    fn apply(self, t: &mut RedemptionTree) {
        let Ok(preimage) = hex::decode(&self.preimage) else {
            return;
        };
        match self.rejected {
            Some(reason) => {
                t.reject(RejectedShare {
                    seq: 0,
                    header: preimage,
                    target_bits: self.target_bits,
                    ntime: self.ntime,
                    at_ms: self.at_ms.unwrap_or_default(),
                    reason: (!reason.is_empty()).then_some(reason),
                });
            }
            None => {
                t.push(
                    preimage,
                    self.target_bits,
                    self.ntime,
                    LeafInfo {
                        credited_ms: self.at_ms,
                        filled_hashes: self.filled.as_deref().and_then(|f| f.parse().ok()),
                        sent_ms: self.sent_ms,
                        rig_hashrate_hs: self.rig_hs,
                    },
                );
            }
        }
    }
}

/// In-memory state of one redemption.
#[derive(Debug)]
enum Entry {
    /// Tree and shares held in memory.
    Live(RedemptionTree),
    /// Evicted: only the counts are held; the shares are in the journal.
    Evicted {
        leaf_count: u64,
        rejected_count: u64,
    },
}

impl Entry {
    fn leaf_count(&self) -> u64 {
        match self {
            Entry::Live(t) => t.leaves.len() as u64,
            Entry::Evicted { leaf_count, .. } => *leaf_count,
        }
    }

    fn rejected_count(&self) -> u64 {
        match self {
            Entry::Live(t) => t.rejected.len() as u64,
            Entry::Evicted { rejected_count, .. } => *rejected_count,
        }
    }
}

/// All redemptions' trees, shared by every connection and the control API.
#[derive(Debug)]
pub struct ShareAudit {
    trees: Mutex<HashMap<RedemptionId, Entry>>,
    journal: Option<Journal>,
    events: broadcast::Sender<ShareEvent>,
}

impl Default for ShareAudit {
    fn default() -> Self {
        Self {
            trees: Mutex::default(),
            journal: None,
            events: broadcast::channel(SHARE_EVENTS_BUFFER).0,
        }
    }
}

impl ShareAudit {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every share journaled from now on, for every redemption. A receiver
    /// that falls more than [`SHARE_EVENTS_BUFFER`] behind gets `Lagged`
    /// and should re-read what it missed with [`Self::page`] and
    /// [`Self::rejected_page`].
    pub fn subscribe(&self) -> broadcast::Receiver<ShareEvent> {
        self.events.subscribe()
    }

    /// Trees backed by the journal at `path`: rebuilt from it now, and
    /// every later share appended to it.
    pub fn persistent(path: &Path) -> io::Result<Self> {
        Self::persistent_evicting(path, |_| false)
    }

    /// Like [`Self::persistent`], but redemptions for which `evicted`
    /// returns true (finished ones) are restored evicted: only their
    /// counts are kept in memory.
    pub fn persistent_evicting(
        path: &Path,
        evicted: impl Fn(&RedemptionId) -> bool,
    ) -> io::Result<Self> {
        let (journal, records, skipped) = Journal::open::<LeafRecord>(path)?;
        if skipped > 0 {
            tracing::warn!(?path, skipped, "skipped unreadable share audit lines");
        }
        let audit = Self::new();
        let (mut live, mut archived) = (0usize, 0usize);
        {
            let mut trees = audit.lock();
            for r in records {
                if hex::decode(&r.preimage).is_err() {
                    continue;
                }
                let id = r.id;
                let entry = trees.entry(id).or_insert_with(|| {
                    if evicted(&id) {
                        Entry::Evicted {
                            leaf_count: 0,
                            rejected_count: 0,
                        }
                    } else {
                        Entry::Live(RedemptionTree::default())
                    }
                });
                match entry {
                    Entry::Live(t) => {
                        r.apply(t);
                        live += 1;
                    }
                    Entry::Evicted {
                        leaf_count,
                        rejected_count,
                    } => {
                        if r.rejected.is_some() {
                            *rejected_count += 1;
                        } else {
                            *leaf_count += 1;
                        }
                        archived += 1;
                    }
                }
            }
        }
        tracing::info!(?path, live, archived, "restored share audit trees");
        Ok(Self {
            journal: Some(journal),
            ..audit
        })
    }

    /// Append one credited share to `id`'s tree. `seq` is assigned here
    /// (0, 1, 2, … per redemption) and returned.
    pub fn append(&self, id: RedemptionId, preimage: Vec<u8>, target_bits: u32, ntime: u32) -> u64 {
        self.append_credited(id, preimage, target_bits, ntime, None)
    }

    /// Like [`Self::append`], recording the redemption's delivered hashes
    /// after this share.
    pub fn append_credited(
        &self,
        id: RedemptionId,
        preimage: Vec<u8>,
        target_bits: u32,
        ntime: u32,
        accumulated_hashes: Option<u128>,
    ) -> u64 {
        self.append_credited_with(
            id,
            preimage,
            target_bits,
            ntime,
            accumulated_hashes,
            ShareTiming::default(),
        )
    }

    /// Like [`Self::append_credited`], also recording when the share was
    /// sent on to the pool (kept no later than its credit time) and its
    /// rig's hashrate.
    pub fn append_credited_with(
        &self,
        id: RedemptionId,
        preimage: Vec<u8>,
        target_bits: u32,
        ntime: u32,
        accumulated_hashes: Option<u128>,
        timing: ShareTiming,
    ) -> u64 {
        let credited_ms = now_ms();
        let info = LeafInfo {
            credited_ms: Some(credited_ms),
            filled_hashes: accumulated_hashes,
            sent_ms: timing.sent_ms.map(|s| s.min(credited_ms)),
            rig_hashrate_hs: timing.rig_hashrate_hs,
        };
        let mut trees = self.lock();
        self.write(LeafRecord {
            id,
            preimage: hex::encode(&preimage),
            target_bits,
            ntime,
            at_ms: info.credited_ms,
            filled: accumulated_hashes.map(|h| h.to_string()),
            sent_ms: info.sent_ms,
            rig_hs: info.rig_hashrate_hs,
            rejected: None,
        });
        let event = (self.events.receiver_count() > 0).then(|| ShareLeaf {
            preimage: preimage.clone(),
            target_bits,
            ntime,
            seq: 0,
        });
        let seq = match entry(&mut trees, id) {
            Entry::Live(t) => t.push(preimage, target_bits, ntime, info),
            // A late leaf for an evicted redemption: it is in the journal
            // (written above); only the count moves.
            Entry::Evicted { leaf_count, .. } => {
                *leaf_count += 1;
                *leaf_count - 1
            }
        };
        if let Some(mut leaf) = event {
            leaf.seq = seq;
            // Sent under the tree lock, so subscribers see seq order.
            let _ = self.events.send(ShareEvent {
                id,
                kind: ShareKind::Accepted { leaf, info },
            });
        }
        seq
    }

    /// Record a share the pool rejected for `id` (never credited, never in
    /// the tree). `header` may be empty when it couldn't be rebuilt.
    /// Returns its rejected `seq`.
    pub fn reject(
        &self,
        id: RedemptionId,
        header: Vec<u8>,
        target_bits: u32,
        ntime: u32,
        reason: Option<String>,
    ) -> u64 {
        let at_ms = now_ms();
        let mut trees = self.lock();
        self.write(LeafRecord {
            id,
            preimage: hex::encode(&header),
            target_bits,
            ntime,
            at_ms: Some(at_ms),
            filled: None,
            sent_ms: None,
            rig_hs: None,
            rejected: Some(reason.clone().unwrap_or_default()),
        });
        let share = RejectedShare {
            seq: 0,
            header,
            target_bits,
            ntime,
            at_ms,
            reason,
        };
        let seq = match entry(&mut trees, id) {
            Entry::Live(t) => t.reject(share.clone()),
            Entry::Evicted { rejected_count, .. } => {
                *rejected_count += 1;
                *rejected_count - 1
            }
        };
        if self.events.receiver_count() > 0 {
            let _ = self.events.send(ShareEvent {
                id,
                kind: ShareKind::Rejected(RejectedShare { seq, ..share }),
            });
        }
        seq
    }

    fn write(&self, record: LeafRecord) {
        if let Some(j) = &self.journal {
            // Written under the tree lock, so file order = seq order.
            if let Err(e) = j.append(&record) {
                tracing::error!(error = %e, path = ?j.path(), "share audit journal write failed");
            }
        }
    }

    /// Drop `id`'s tree and shares from memory, keeping only its counts.
    /// Later [`Self::head`] and [`Self::proof`] calls rebuild it from the
    /// journal. Does nothing without a journal (the shares would be lost)
    /// or for a redemption this audit has not seen. Returns true if a tree
    /// was evicted.
    pub fn evict(&self, id: &RedemptionId) -> bool {
        if self.journal.is_none() {
            return false;
        }
        let mut trees = self.lock();
        match trees.get_mut(id) {
            Some(e @ Entry::Live(_)) => {
                *e = Entry::Evicted {
                    leaf_count: e.leaf_count(),
                    rejected_count: e.rejected_count(),
                };
                true
            }
            _ => false,
        }
    }

    /// Redemptions whose trees are held in memory.
    pub fn live_ids(&self) -> Vec<RedemptionId> {
        self.lock()
            .iter()
            .filter(|(_, e)| matches!(e, Entry::Live(_)))
            .map(|(id, _)| *id)
            .collect()
    }

    /// Runs `f` on `id`'s tree, from memory or rebuilt from the journal;
    /// `None` when there is none.
    fn with_tree<T>(&self, id: &RedemptionId, f: impl Fn(&RedemptionTree) -> T) -> Option<T> {
        match self.lock().get(id) {
            Some(Entry::Live(t)) => return Some(f(t)),
            Some(Entry::Evicted { .. }) => {}
            None => return None,
        }
        self.load(id).as_ref().map(f)
    }

    /// Root and leaf count for `id`. A redemption with no credited shares
    /// yet (or one this proxy has never seen) has no root.
    pub fn head(&self, id: &RedemptionId) -> TreeHead {
        self.with_tree(id, |t| TreeHead {
            root: t.tree.root(),
            leaf_count: t.leaves.len() as u64,
        })
        .unwrap_or(TreeHead {
            root: None,
            leaf_count: 0,
        })
    }

    /// Inclusion proof for leaf `index` of `id`'s tree, against the
    /// current root. `None` if there is no such leaf.
    pub fn proof(&self, id: &RedemptionId, index: u64) -> Option<LeafProof> {
        if let Some(Entry::Evicted { leaf_count, .. }) = self.lock().get(id) {
            if index >= *leaf_count {
                return None;
            }
        }
        self.with_tree(id, |t| {
            let leaf = t.leaves.get(usize::try_from(index).ok()?)?.clone();
            Some(LeafProof {
                leaf_hash: leaf.leaf_hash(),
                root: t.tree.root()?,
                proof: t.tree.inclusion_proof(index)?,
                leaf,
            })
        })
        .flatten()
    }

    /// Up to `limit` leaves of `id`'s tree from `from` on, plus the whole
    /// tree's root and leaf count. A redemption with no shares (or one this
    /// audit has never seen) answers an empty page with no root.
    pub fn page(&self, id: &RedemptionId, from: u64, limit: usize) -> LeafPage {
        self.with_tree(id, |t| {
            let (start, end) = window(t.leaves.len(), from, limit);
            LeafPage {
                root: t.tree.root(),
                leaf_count: t.leaves.len() as u64,
                leaves: t.leaves[start..end].to_vec(),
                info: t.info[start..end].to_vec(),
            }
        })
        .unwrap_or(LeafPage {
            root: None,
            leaf_count: 0,
            leaves: Vec::new(),
            info: Vec::new(),
        })
    }

    /// Up to `limit` of `id`'s rejected shares from `from` on, plus how
    /// many it has.
    pub fn rejected_page(&self, id: &RedemptionId, from: u64, limit: usize) -> RejectedPage {
        self.with_tree(id, |t| {
            let (start, end) = window(t.rejected.len(), from, limit);
            RejectedPage {
                count: t.rejected.len() as u64,
                shares: t.rejected[start..end].to_vec(),
            }
        })
        .unwrap_or_default()
    }

    /// Rebuild an evicted redemption's tree from the journal (not cached).
    fn load(&self, id: &RedemptionId) -> Option<RedemptionTree> {
        let path = self.journal.as_ref()?.path();
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) => {
                tracing::error!(error = %e, ?path, "share audit journal read failed");
                return None;
            }
        };
        let mut t = RedemptionTree::default();
        for line in BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            let Ok(r) = serde_json::from_str::<LeafRecord>(&line) else {
                continue;
            };
            if r.id == *id {
                r.apply(&mut t);
            }
        }
        Some(t)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<RedemptionId, Entry>> {
        self.trees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// `from..from+limit`, clipped to `len`.
fn window(len: usize, from: u64, limit: usize) -> (usize, usize) {
    let start = usize::try_from(from).unwrap_or(usize::MAX).min(len);
    (start, start.saturating_add(limit).min(len))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

fn entry(trees: &mut HashMap<RedemptionId, Entry>, id: RedemptionId) -> &mut Entry {
    trees
        .entry(id)
        .or_insert_with(|| Entry::Live(RedemptionTree::default()))
}

impl RedemptionTree {
    fn push(&mut self, preimage: Vec<u8>, target_bits: u32, ntime: u32, info: LeafInfo) -> u64 {
        let seq = self.leaves.len() as u64;
        let leaf = ShareLeaf {
            preimage,
            target_bits,
            ntime,
            seq,
        };
        self.tree.push(&leaf);
        self.leaves.push(leaf);
        self.info.push(info);
        seq
    }

    fn reject(&mut self, mut share: RejectedShare) -> u64 {
        share.seq = self.rejected.len() as u64;
        self.rejected.push(share);
        self.rejected.len() as u64 - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashu_core::share::verify_inclusion;

    fn id(n: u8) -> RedemptionId {
        RedemptionId::from_bytes([n; 16])
    }

    #[test]
    fn unknown_redemption_has_no_root() {
        let a = ShareAudit::new();
        assert_eq!(
            a.head(&id(1)),
            TreeHead {
                root: None,
                leaf_count: 0
            }
        );
        assert!(a.proof(&id(1), 0).is_none());
    }

    #[test]
    fn seq_is_per_redemption() {
        let a = ShareAudit::new();
        assert_eq!(a.append(id(1), vec![1; 80], 0x1d00_ffff, 10), 0);
        assert_eq!(a.append(id(2), vec![2; 80], 0x1d00_ffff, 10), 0);
        assert_eq!(a.append(id(1), vec![3; 80], 0x1d00_ffff, 11), 1);
        assert_eq!(a.head(&id(1)).leaf_count, 2);
        assert_eq!(a.head(&id(2)).leaf_count, 1);
        assert_ne!(a.head(&id(1)).root, a.head(&id(2)).root);
    }

    #[test]
    fn every_leaf_proves_against_the_current_root() {
        let a = ShareAudit::new();
        for i in 0..7u8 {
            a.append(id(1), vec![i; 80], 0x1d00_ffff, u32::from(i));
        }
        let root = a.head(&id(1)).root.unwrap();
        for i in 0..7 {
            let p = a.proof(&id(1), i).unwrap();
            assert_eq!(p.root, root);
            assert_eq!(p.leaf.seq, i);
            assert_eq!(p.leaf.leaf_hash(), p.leaf_hash);
            assert!(verify_inclusion(&p.leaf_hash, &p.proof, &root));
        }
        assert!(a.proof(&id(1), 7).is_none());
    }

    #[test]
    fn persistent_trees_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share-audit.jsonl");
        let root = {
            let a = ShareAudit::persistent(&path).unwrap();
            for i in 0..5u8 {
                a.append(id(1), vec![i; 80], 0x1d00_ffff, u32::from(i));
            }
            a.append(id(2), vec![9; 80], 0x1d00_ffff, 1);
            a.head(&id(1)).root.unwrap()
        };
        let a = ShareAudit::persistent(&path).unwrap();
        assert_eq!(a.head(&id(1)).root, Some(root));
        assert_eq!(a.head(&id(1)).leaf_count, 5);
        assert_eq!(a.head(&id(2)).leaf_count, 1);
        // Appends continue the sequence.
        assert_eq!(a.append(id(1), vec![7; 80], 0x1d00_ffff, 7), 5);
        drop(a);
        let a = ShareAudit::persistent(&path).unwrap();
        let p = a.proof(&id(1), 5).unwrap();
        assert_eq!(p.leaf.seq, 5);
        assert!(verify_inclusion(&p.leaf_hash, &p.proof, &p.root));
    }

    #[test]
    fn evicted_tree_proves_from_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share-audit.jsonl");
        let a = ShareAudit::persistent(&path).unwrap();
        for i in 0..6u8 {
            a.append(id(1), vec![i; 80], 0x1d00_ffff, u32::from(i));
        }
        a.append(id(2), vec![9; 80], 0x1d00_ffff, 1);
        let before = a.head(&id(1));
        let proof_before = a.proof(&id(1), 4).unwrap();

        assert!(a.evict(&id(1)));
        assert!(!a.evict(&id(1)), "already evicted");
        assert_eq!(a.live_ids(), vec![id(2)]);
        assert_eq!(a.head(&id(1)), before);
        assert_eq!(a.proof(&id(1), 4).unwrap(), proof_before);
        assert!(a.proof(&id(1), 6).is_none());

        // A late leaf keeps the sequence and lands in the rebuilt tree.
        assert_eq!(a.append(id(1), vec![7; 80], 0x1d00_ffff, 7), 6);
        let p = a.proof(&id(1), 6).unwrap();
        assert_eq!(p.leaf.seq, 6);
        assert!(verify_inclusion(&p.leaf_hash, &p.proof, &p.root));
        assert_eq!(a.head(&id(1)).leaf_count, 7);
    }

    #[test]
    fn restore_can_start_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share-audit.jsonl");
        let root = {
            let a = ShareAudit::persistent(&path).unwrap();
            for i in 0..3u8 {
                a.append(id(1), vec![i; 80], 0x1d00_ffff, u32::from(i));
            }
            a.append(id(2), vec![9; 80], 0x1d00_ffff, 1);
            a.head(&id(1)).root
        };
        let a = ShareAudit::persistent_evicting(&path, |r| *r == id(1)).unwrap();
        assert_eq!(a.live_ids(), vec![id(2)]);
        assert_eq!(a.head(&id(1)).root, root);
        assert_eq!(a.head(&id(1)).leaf_count, 3);
    }

    #[test]
    fn pages_cover_the_tree_and_carry_its_root() {
        let a = ShareAudit::new();
        assert_eq!(a.page(&id(1), 0, 10).leaf_count, 0);
        assert!(a.page(&id(1), 0, 10).root.is_none());
        for i in 0..5u8 {
            a.append(id(1), vec![i; 80], 0x1d00_ffff, u32::from(i));
        }
        let head = a.head(&id(1));
        let p = a.page(&id(1), 0, 2);
        assert_eq!((p.root, p.leaf_count), (head.root, 5));
        assert_eq!(p.leaves.iter().map(|l| l.seq).collect::<Vec<_>>(), [0, 1]);
        let p = a.page(&id(1), 3, 10);
        assert_eq!(p.leaves.iter().map(|l| l.seq).collect::<Vec<_>>(), [3, 4]);
        assert!(a.page(&id(1), 5, 10).leaves.is_empty());
        assert!(a.page(&id(1), u64::MAX, 10).leaves.is_empty());
    }

    fn accepted(e: ShareEvent) -> (RedemptionId, ShareLeaf, LeafInfo) {
        match e.kind {
            ShareKind::Accepted { leaf, info } => (e.id, leaf, info),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn subscribers_get_each_share_in_seq_order() {
        let a = ShareAudit::new();
        // Nobody listening: nothing is built or sent.
        a.append(id(1), vec![9; 80], 0x1d00_ffff, 1);
        a.reject(id(1), vec![], 0x1d00_ffff, 1, None);
        let mut rx = a.subscribe();
        a.append(id(1), vec![1; 80], 0x1d00_ffff, 2);
        a.append_credited(id(2), vec![2; 80], 0x1c00_ffff, 3, Some(1 << 40));
        a.reject(id(1), vec![3; 80], 0x1d00_ffff, 4, Some("stale".into()));
        let (rid, leaf, info) = accepted(rx.try_recv().unwrap());
        assert_eq!((rid, leaf.seq, leaf.ntime), (id(1), 1, 2));
        assert_eq!(leaf.preimage, vec![1; 80]);
        assert_eq!(info.filled_hashes, None);
        assert!(info.credited_ms.unwrap() > 0);
        let (rid, leaf, info) = accepted(rx.try_recv().unwrap());
        assert_eq!((rid, leaf.seq, leaf.target_bits), (id(2), 0, 0x1c00_ffff));
        assert_eq!(info.filled_hashes, Some(1 << 40));
        let e = rx.try_recv().unwrap();
        assert_eq!(e.id, id(1));
        match e.kind {
            ShareKind::Rejected(r) => {
                assert_eq!((r.seq, r.ntime), (1, 4));
                assert_eq!(r.reason.as_deref(), Some("stale"));
                assert!(r.at_ms > 0);
            }
            other => panic!("{other:?}"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn records_when_a_share_was_sent_and_its_rig_rate_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share-audit.jsonl");
        let a = ShareAudit::persistent(&path).unwrap();
        let sent = |ms, hs| ShareTiming {
            sent_ms: Some(ms),
            rig_hashrate_hs: hs,
        };
        a.append_credited_with(
            id(1),
            vec![1; 80],
            0x1d00_ffff,
            1,
            Some(7),
            sent(1_000, Some(14_000_000_000_000)),
        );
        // A sent time from the future (clock skew) is held to the credit time.
        a.append_credited_with(
            id(1),
            vec![2; 80],
            0x1d00_ffff,
            2,
            Some(8),
            sent(u64::MAX, None),
        );
        a.append(id(1), vec![3; 80], 0x1d00_ffff, 3);
        let check = |a: &ShareAudit| {
            let page = a.page(&id(1), 0, 10);
            assert_eq!(page.info[0].sent_ms, Some(1_000));
            assert_eq!(page.info[0].rig_hashrate_hs, Some(14_000_000_000_000));
            assert_eq!(page.info[1].rig_hashrate_hs, None);
            assert_eq!(page.info[1].sent_ms, page.info[1].credited_ms);
            assert_eq!(page.info[2].sent_ms, None);
        };
        check(&a);
        a.evict(&id(1));
        check(&a);
        drop(a);
        check(&ShareAudit::persistent(&path).unwrap());
    }

    #[test]
    fn rejected_shares_stay_out_of_the_tree_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share-audit.jsonl");
        let a = ShareAudit::persistent(&path).unwrap();
        a.append_credited(
            id(1),
            vec![1; 80],
            0x1d00_ffff,
            1,
            Some(12345678901234567890123),
        );
        assert_eq!(
            a.reject(id(1), vec![2; 80], 0x1d00_ffff, 2, Some("low diff".into())),
            0
        );
        assert_eq!(a.reject(id(1), vec![], 0x1c00_ffff, 3, None), 1);
        a.append(id(1), vec![3; 80], 0x1d00_ffff, 4);
        let head = a.head(&id(1));
        assert_eq!(head.leaf_count, 2, "rejected shares aren't leaves");
        let page = a.page(&id(1), 0, 10);
        assert_eq!(page.info[0].filled_hashes, Some(12345678901234567890123));
        assert!(page.info[1].credited_ms.is_some());
        let rej = a.rejected_page(&id(1), 0, 10);
        assert_eq!(rej.count, 2);
        assert_eq!(rej.shares[0].reason.as_deref(), Some("low diff"));
        assert!(rej.shares[1].header.is_empty() && rej.shares[1].reason.is_none());
        assert_eq!(a.rejected_page(&id(1), 1, 10).shares.len(), 1);
        assert_eq!(a.rejected_page(&id(9), 0, 10), RejectedPage::default());

        // Restart: the same, live or evicted.
        for evicted in [false, true] {
            let copy = dir.path().join(format!("copy-{evicted}.jsonl"));
            std::fs::copy(&path, &copy).unwrap();
            let b = ShareAudit::persistent_evicting(&copy, |_| evicted).unwrap();
            assert_eq!(b.head(&id(1)), head);
            assert_eq!(b.page(&id(1), 0, 10), page);
            assert_eq!(b.rejected_page(&id(1), 0, 10), rej);
            // Late shares for an evicted redemption only move the counts.
            assert_eq!(b.reject(id(1), vec![], 0x1d00_ffff, 5, None), 2);
            assert_eq!(b.append(id(1), vec![4; 80], 0x1d00_ffff, 6), 2);
        }
        // Evicting keeps both counts.
        let c = ShareAudit::persistent(&path).unwrap();
        assert!(c.evict(&id(1)));
        assert_eq!(c.reject(id(1), vec![], 0x1d00_ffff, 7, None), 2);
        assert_eq!(c.rejected_page(&id(1), 0, 100).count, 3);
    }

    #[test]
    fn old_journal_lines_read_without_times() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share-audit.jsonl");
        let rid = serde_json::to_string(&id(1)).unwrap();
        std::fs::write(
            &path,
            format!(
                "{{\"id\":{rid},\"preimage\":\"{}\",\"target_bits\":486604799,\"ntime\":1}}\n",
                "ab".repeat(80)
            ),
        )
        .unwrap();
        let a = ShareAudit::persistent(&path).unwrap();
        assert_eq!(a.page(&id(1), 0, 10).info, vec![LeafInfo::default()]);
    }

    #[test]
    fn evicted_pages_come_from_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("share-audit.jsonl");
        let a = ShareAudit::persistent(&path).unwrap();
        for i in 0..4u8 {
            a.append(id(1), vec![i; 80], 0x1d00_ffff, u32::from(i));
        }
        let live = a.page(&id(1), 1, 2);
        assert!(a.evict(&id(1)));
        assert_eq!(a.page(&id(1), 1, 2), live);
    }

    #[test]
    fn memory_only_audit_never_evicts() {
        let a = ShareAudit::new();
        a.append(id(1), vec![1; 80], 0x1d00_ffff, 1);
        assert!(!a.evict(&id(1)));
        assert_eq!(a.head(&id(1)).leaf_count, 1);
    }
}
