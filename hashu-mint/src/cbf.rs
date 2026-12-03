//! Private payment detection for the on-chain rail: a BIP-157/158 compact
//! block filter light client ([`bip157`], the node under `bdk_kyoto`).
//!
//! Nothing it downloads depends on whose addresses it watches. For each
//! block it gets the header and the compact filter from Bitcoin peers,
//! tests the filter against the watched scripts locally, and downloads the
//! full block only when the filter matches (a false positive costs a block
//! download, not privacy). Confirmations come from the header chain's proof
//! of work, so a peer cannot fake one. Unconfirmed transactions are never
//! looked at: payments count from their first confirmation.
//!
//! Compared with Esplora (which is asked about every order's address), no
//! server learns which addresses or transactions belong to the mine. What a
//! peer still sees: our IP (use pinned peers and/or a SOCKS5 proxy such as
//! Tor) and which blocks we download (one per filter match).
//!
//! One [`CbfSource`] runs per network and serves every rail on it: the
//! operator's xpub and each supplier's. Its state (scanned tip, recent
//! headers for reorg detection, payments found) is saved to JSON so a
//! restart resumes where it stopped and rescans the blocks it missed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use bip157::chain::{BlockHeaderChanges, ChainState, IndexedHeader};
use bip157::{Builder, Client, Event, HashCheckpoint, Requester, SyncUpdate, TrustedPeer};
use bitcoin::consensus::encode;
use bitcoin::{Address, Block, BlockHash, Network, ScriptBuf};
use cdk::cdk_payment::Error;
use serde::{Deserialize, Serialize};

use crate::onchain::{AddressSource, Received};

/// One output paying a watched address, in a block on the best chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Hit {
    txid: String,
    vout: u32,
    value: u64,
    height: u32,
    block: String,
}

/// What is saved between runs.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    /// Recent headers ending at the last fully scanned tip, as
    /// `(height, consensus hex)`, so a restart can see a reorg.
    #[serde(default)]
    headers: Vec<(u32, String)>,
    /// Payments found, by address.
    #[serde(default)]
    hits: HashMap<String, Vec<Hit>>,
}

#[derive(Debug, Default)]
struct State {
    /// Watched output scripts and their addresses.
    watched: HashMap<ScriptBuf, String>,
    /// Height every filter has been checked to (the synced tip).
    synced: Option<u32>,
    headers: BTreeMap<u32, bitcoin::block::Header>,
    hits: HashMap<String, Vec<Hit>>,
}

impl State {
    /// Record outputs of `block` (at `height`) that pay a watched script.
    /// Idempotent: a rescanned block adds nothing twice.
    fn apply_block(&mut self, height: u32, block: &Block) -> usize {
        let hash = block.block_hash().to_string();
        let mut found = 0;
        for tx in &block.txdata {
            let txid = tx.compute_txid().to_string();
            for (vout, out) in tx.output.iter().enumerate() {
                let Some(address) = self.watched.get(&out.script_pubkey) else {
                    continue;
                };
                let hit = Hit {
                    txid: txid.clone(),
                    vout: vout as u32,
                    value: out.value.to_sat(),
                    height,
                    block: hash.clone(),
                };
                let hits = self.hits.entry(address.clone()).or_default();
                if !hits
                    .iter()
                    .any(|h| h.txid == hit.txid && h.vout == hit.vout)
                {
                    tracing::info!(%address, txid = %hit.txid, sats = hit.value, height, "on-chain payment found in block");
                    hits.push(hit);
                    found += 1;
                }
            }
        }
        found
    }

    /// Forget payments in blocks a reorg removed.
    fn unwind(&mut self, removed: &HashSet<String>, lowest: u32) {
        for hits in self.hits.values_mut() {
            hits.retain(|h| !removed.contains(&h.block));
        }
        self.hits.retain(|_, h| !h.is_empty());
        self.headers.retain(|h, _| *h < lowest);
        if let Some(s) = self.synced {
            if s >= lowest {
                self.synced = Some(lowest.saturating_sub(1));
            }
        }
    }

    /// What `address` received above height `after`, split by whether
    /// `confirmations` blocks bury it, and the first paying txid. Nothing
    /// counts before the first sync.
    fn received(
        &self,
        address: &str,
        confirmations: u64,
        after: u32,
    ) -> (Received, Option<String>) {
        let (Some(tip), Some(hits)) = (self.synced, self.hits.get(address)) else {
            return (Received::default(), None);
        };
        let mut r = Received::default();
        let mut first: Option<&Hit> = None;
        for h in hits {
            if h.height > tip || h.height <= after {
                continue;
            }
            let depth = u64::from(tip - h.height + 1);
            if depth >= confirmations.max(1) {
                r.confirmed += h.value;
            } else {
                r.pending += h.value;
            }
            if first.is_none_or(|f| h.height < f.height) {
                first = Some(h);
            }
        }
        (r, first.map(|h| h.txid.clone()))
    }

    fn saved(&self) -> Saved {
        Saved {
            headers: self
                .headers
                .iter()
                .map(|(h, hd)| (*h, encode::serialize_hex(hd)))
                .collect(),
            hits: self.hits.clone(),
        }
    }
}

/// How to reach the Bitcoin network.
#[derive(Debug, Clone, Default)]
pub struct CbfConfig {
    /// Peers to use. When set, the client talks only to these (pinned
    /// peers, like a wallet in an enclave); otherwise it finds peers that
    /// serve compact filters through DNS seeds.
    pub peers: Vec<SocketAddr>,
    /// SOCKS5 proxy (e.g. Tor at 127.0.0.1:9050) for every connection.
    pub socks5: Option<SocketAddr>,
    /// Where to start on the very first run (no saved state), strictly
    /// after this block. Later runs resume from the saved tip.
    pub checkpoint: Option<(u32, BlockHash)>,
}

#[derive(Debug)]
struct Inner {
    network: Network,
    state: Mutex<State>,
    persist: Option<PathBuf>,
    requester: OnceLock<Requester>,
    /// Height this run started scanning from, for rescans when an older
    /// quote's address is watched after the scan began.
    run_from: OnceLock<u32>,
}

/// [`AddressSource`] backed by a compact block filter light client. Cheap
/// to clone; clones share state.
#[derive(Debug, Clone)]
pub struct CbfSource {
    inner: Arc<Inner>,
}

impl CbfSource {
    /// A source for `network`, loading saved state from `persist` if any.
    /// Not connected until [`CbfSource::start`].
    pub fn new(network: Network, persist: Option<PathBuf>) -> Result<Self, String> {
        let mut state = State::default();
        if let Some(path) = &persist {
            match std::fs::read(path) {
                Ok(b) => {
                    let saved: Saved = serde_json::from_slice(&b)
                        .map_err(|e| format!("read {}: {e}", path.display()))?;
                    for (h, hex) in saved.headers {
                        let header = encode::deserialize_hex(&hex)
                            .map_err(|e| format!("read {}: header {h}: {e}", path.display()))?;
                        state.headers.insert(h, header);
                    }
                    state.hits = saved.hits;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("read {}: {e}", path.display())),
            }
        }
        Ok(Self {
            inner: Arc::new(Inner {
                network,
                state: Mutex::new(state),
                persist,
                requester: OnceLock::new(),
                run_from: OnceLock::new(),
            }),
        })
    }

    /// The file a network's state lives in.
    pub fn state_path(dir: &Path, network: Network) -> PathBuf {
        dir.join(format!("onchain-cbf-{network}.json"))
    }

    pub fn network(&self) -> Network {
        self.inner.network
    }

    /// Whether the client has a saved tip to resume from.
    pub fn has_saved_tip(&self) -> bool {
        !self.lock().headers.is_empty()
    }

    /// Height of the last fully scanned block, once synced.
    pub fn synced_height(&self) -> Option<u32> {
        self.lock().synced
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn save(&self, state: &State) {
        let Some(path) = &self.inner.persist else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        let res = serde_json::to_vec(&state.saved())
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(&tmp, b))
            .and_then(|_| std::fs::rename(&tmp, path));
        if let Err(e) = res {
            tracing::error!(path = %path.display(), "saving light client state failed: {e}");
        }
    }

    /// Connect to the network and keep scanning in the background. Starts
    /// after the saved tip, else after `cfg.checkpoint`; with neither it
    /// is an error (scanning from genesis would download every filter).
    pub fn start(&self, cfg: &CbfConfig) -> Result<(), String> {
        let chain_state = {
            let st = self.lock();
            if !st.headers.is_empty() {
                ChainState::Snapshot(
                    st.headers
                        .iter()
                        .map(|(h, header)| IndexedHeader {
                            height: *h,
                            header: *header,
                        })
                        .collect(),
                )
            } else if let Some((height, hash)) = cfg.checkpoint {
                ChainState::Checkpoint(HashCheckpoint::new(height, hash))
            } else if self.inner.network == Network::Regtest {
                ChainState::Checkpoint(HashCheckpoint::from_genesis(self.inner.network))
            } else {
                return Err("no starting block for the light client: set HASHU_ONCHAIN_CHECKPOINT (height:hash)".into());
            }
        };
        let from = match &chain_state {
            ChainState::Snapshot(h) => h.first().map(|h| h.height).unwrap_or(0),
            ChainState::Checkpoint(c) => c.height,
        };
        let _ = self.inner.run_from.set(from);

        let mut builder = Builder::new(self.inner.network).chain_state(chain_state);
        if !cfg.peers.is_empty() {
            builder = builder
                .add_peers(cfg.peers.iter().map(|a| TrustedPeer::from_socket_addr(*a)))
                .whitelist_only()
                .required_peers(cfg.peers.len().min(u8::MAX as usize) as u8);
        }
        if let Some(proxy) = cfg.socks5 {
            builder = builder.socks5_proxy(proxy);
        }
        let (node, client) = builder.build();
        let Client {
            requester,
            mut info_rx,
            mut warn_rx,
            event_rx,
        } = client;
        let _ = self.inner.requester.set(requester.clone());
        let network = self.inner.network;
        tokio::spawn(async move {
            if let Err(e) = node.run().await {
                tracing::error!(%network, "light client stopped: {e}");
            }
        });
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    i = info_rx.recv() => match i {
                        Some(i) => tracing::debug!(%network, "light client: {i}"),
                        None => break,
                    },
                    w = warn_rx.recv() => match w {
                        Some(w) => tracing::debug!(%network, "light client: {w}"),
                        None => break,
                    },
                }
            }
        });
        let this = self.clone();
        tokio::spawn(async move { this.run(requester, event_rx).await });
        tracing::info!(%network, from, "on-chain light client started (compact block filters)");
        Ok(())
    }

    async fn run(self, requester: Requester, mut events: bip157::EventReceiver) {
        while let Some(event) = events.recv().await {
            match event {
                Event::IndexedFilter(f) => {
                    let hit = {
                        let st = self.lock();
                        !st.watched.is_empty() && f.contains_any(st.watched.keys())
                    };
                    if !hit {
                        continue;
                    }
                    match requester.get_block(f.block_hash()).await {
                        Ok(b) => {
                            let mut st = self.lock();
                            if st.apply_block(b.height, &b.block) > 0 {
                                self.save(&st);
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                height = f.height(),
                                "light client could not fetch a matching block: {e}; rescanning"
                            );
                            let _ = requester.rescan_from(f.height().saturating_sub(1));
                        }
                    }
                }
                Event::ChainUpdate(BlockHeaderChanges::Reorganized {
                    reorganized,
                    accepted: _,
                }) => self.on_reorg(&reorganized),
                Event::ChainUpdate(_) => {}
                Event::FiltersSynced(u) => self.on_synced(&u),
            }
        }
        tracing::warn!(network = %self.inner.network, "light client event stream ended");
    }

    /// Blocks left the best chain: forget payments found in them.
    fn on_reorg(&self, reorganized: &[IndexedHeader]) {
        let removed: HashSet<String> = reorganized
            .iter()
            .map(|h| h.block_hash().to_string())
            .collect();
        let lowest = reorganized.iter().map(|h| h.height).min().unwrap_or(0);
        tracing::warn!(blocks = removed.len(), lowest, "light client saw a reorg");
        let mut st = self.lock();
        st.unwind(&removed, lowest);
        self.save(&st);
    }

    /// Every filter up to the tip has been checked: payments now count.
    fn on_synced(&self, u: &SyncUpdate) {
        let mut st = self.lock();
        st.synced = Some(u.tip().height);
        st.headers = u.recent_history().clone();
        self.save(&st);
        tracing::debug!(height = u.tip().height, "light client synced");
    }
}

#[async_trait]
impl AddressSource for CbfSource {
    async fn received(
        &self,
        address: &str,
        confirmations: u64,
        after: u32,
    ) -> Result<(Received, Option<String>), Error> {
        let st = self.lock();
        if st.synced.is_none() {
            return Err(Error::Custom("light client still syncing".into()));
        }
        Ok(st.received(address, confirmations, after))
    }

    async fn tip_height(&self) -> Result<u32, Error> {
        self.synced_height()
            .ok_or_else(|| Error::Custom("light client still syncing".into()))
    }

    fn watch(&self, script: &ScriptBuf, address: &str, existing: bool) {
        let fresh = self
            .lock()
            .watched
            .insert(script.clone(), address.to_string())
            .is_none();
        // An older quote's address added after this run began scanning:
        // look at this run's blocks again for it (hits are idempotent).
        if fresh && existing {
            if let (Some(r), Some(from)) = (self.inner.requester.get(), self.inner.run_from.get()) {
                let _ = r.rescan_from(*from);
            }
        }
    }
}

/// Parse `height:hash`.
pub fn parse_checkpoint(s: &str) -> Result<(u32, BlockHash), String> {
    let (h, hash) = s
        .trim()
        .split_once(':')
        .ok_or("checkpoint must be height:blockhash")?;
    let h: u32 = h
        .trim()
        .parse()
        .map_err(|e| format!("checkpoint height: {e}"))?;
    let hash: BlockHash = hash
        .trim()
        .parse()
        .map_err(|e| format!("checkpoint hash: {e}"))?;
    Ok((h, hash))
}

/// Parse a comma-separated list of `ip:port` peers.
pub fn parse_peers(s: &str) -> Result<Vec<SocketAddr>, String> {
    s.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            p.parse::<SocketAddr>()
                .map_err(|e| format!("peer {p:?} must be ip:port: {e}"))
        })
        .collect()
}

/// The output script of `address` on `network`, for tests and callers that
/// only have a string.
pub fn script_for(address: &str, network: Network) -> Result<ScriptBuf, String> {
    let a: Address<bitcoin::address::NetworkUnchecked> =
        address.parse().map_err(|e| format!("{e}"))?;
    Ok(a.require_network(network)
        .map_err(|e| e.to_string())?
        .script_pubkey())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::absolute::LockTime;
    use bitcoin::block::{Header, Version};
    use bitcoin::hashes::Hash;
    use bitcoin::transaction::Version as TxVersion;
    use bitcoin::{Amount, CompactTarget, Transaction, TxMerkleNode, TxOut};

    /// A regtest address (the BIP-84 vector's first, re-encoded).
    fn addr() -> String {
        let a: Address<bitcoin::address::NetworkUnchecked> =
            "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu"
                .parse()
                .unwrap();
        Address::from_script(&a.assume_checked().script_pubkey(), Network::Regtest)
            .unwrap()
            .to_string()
    }

    fn block(nonce: u32, outs: Vec<(ScriptBuf, u64)>) -> Block {
        let tx = Transaction {
            version: TxVersion::TWO,
            lock_time: LockTime::ZERO,
            input: vec![],
            output: outs
                .into_iter()
                .map(|(s, v)| TxOut {
                    value: Amount::from_sat(v),
                    script_pubkey: s,
                })
                .collect(),
        };
        Block {
            header: Header {
                version: Version::TWO,
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: TxMerkleNode::all_zeros(),
                time: 0,
                bits: CompactTarget::from_consensus(0x207fffff),
                nonce,
            },
            txdata: vec![tx],
        }
    }

    fn watched() -> (State, ScriptBuf) {
        let s = script_for(&addr(), Network::Regtest).unwrap();
        let mut st = State::default();
        st.watched.insert(s.clone(), addr());
        (st, s)
    }

    #[test]
    fn counts_only_confirmed_outputs_to_watched_scripts() {
        let (mut st, s) = watched();
        let other = ScriptBuf::new_op_return([1u8; 4]);
        let b = block(1, vec![(s.clone(), 700), (other, 5), (s.clone(), 300)]);
        assert_eq!(st.apply_block(100, &b), 2);
        // A rescanned block adds nothing twice.
        assert_eq!(st.apply_block(100, &b), 0);
        // Not synced yet: nothing counts.
        assert_eq!(st.received(&addr(), 1, 0).0, Received::default());
        st.synced = Some(100);
        let (r, txid) = st.received(&addr(), 1, 0);
        assert_eq!((r.confirmed, r.pending), (1_000, 0));
        assert_eq!(txid, Some(b.txdata[0].compute_txid().to_string()));
        // Two confirmations asked: one block deep is not enough yet.
        assert_eq!(st.received(&addr(), 2, 0).0.confirmed, 0);
        st.synced = Some(101);
        assert_eq!(st.received(&addr(), 2, 0).0.confirmed, 1_000);
        // An order opened at height 100 or later: block 100 predates it.
        assert_eq!(st.received(&addr(), 1, 100), (Received::default(), None));
        assert_eq!(st.received(&addr(), 1, 99).0.confirmed, 1_000);
    }

    #[test]
    fn a_reorg_forgets_payments_in_removed_blocks() {
        let (mut st, s) = watched();
        let b1 = block(1, vec![(s.clone(), 500)]);
        let b2 = block(2, vec![(s.clone(), 400)]);
        st.apply_block(100, &b1);
        st.apply_block(101, &b2);
        st.synced = Some(101);
        let removed = HashSet::from([b2.block_hash().to_string()]);
        st.unwind(&removed, 101);
        assert_eq!(st.synced, Some(100));
        assert_eq!(st.received(&addr(), 1, 0).0.confirmed, 500);
    }

    #[test]
    fn state_round_trips_through_the_saved_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = CbfSource::state_path(dir.path(), Network::Regtest);
        let src = CbfSource::new(Network::Regtest, Some(path.clone())).unwrap();
        {
            let mut st = src.lock();
            let s = script_for(&addr(), Network::Regtest).unwrap();
            st.watched.insert(s.clone(), addr());
            let b = block(3, vec![(s, 900)]);
            st.apply_block(7, &b);
            st.headers.insert(7, b.header);
            src.save(&st);
        }
        let again = CbfSource::new(Network::Regtest, Some(path)).unwrap();
        assert!(again.has_saved_tip());
        let st = again.lock();
        assert_eq!(st.hits[&addr()][0].value, 900);
        assert_eq!(st.headers[&7].nonce, 3);
    }

    #[test]
    fn parses_checkpoints_and_peers() {
        let (h, hash) = parse_checkpoint(
            "900000:000000000000000000010538edbfd2d5b809a33dd83f284aeea41c6d0d96968a",
        )
        .unwrap();
        assert_eq!(h, 900_000);
        assert!(hash.to_string().ends_with("968a"));
        assert!(parse_checkpoint("900000").is_err());
        assert_eq!(parse_peers("127.0.0.1:8333, [::1]:18444").unwrap().len(), 2);
        assert!(parse_peers("node.example:8333").is_err());
    }

    #[tokio::test]
    async fn not_synced_is_an_error_not_zero() {
        let src = CbfSource::new(Network::Regtest, None).unwrap();
        assert!(src.received(&addr(), 1, 0).await.is_err());
    }

    #[test]
    fn a_bad_saved_file_is_an_error_and_a_missing_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = CbfSource::state_path(dir.path(), Network::Signet);
        assert!(path.ends_with("onchain-cbf-signet.json"));
        let fresh = CbfSource::new(Network::Signet, Some(path.clone())).unwrap();
        assert_eq!(fresh.network(), Network::Signet);
        assert!(!fresh.has_saved_tip());
        assert_eq!(fresh.synced_height(), None);

        std::fs::write(&path, b"not json").unwrap();
        let e = CbfSource::new(Network::Signet, Some(path.clone())).unwrap_err();
        assert!(e.starts_with("read "), "{e}");
        std::fs::write(&path, br#"{"headers":[[5,"zz"]]}"#).unwrap();
        let e = CbfSource::new(Network::Signet, Some(path)).unwrap_err();
        assert!(e.contains("header 5"), "{e}");
        // A directory where the file should be: a read error, not "missing".
        assert!(CbfSource::new(Network::Signet, Some(dir.path().to_path_buf())).is_err());
    }

    #[test]
    fn saving_into_a_missing_directory_is_logged_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone").join("state.json");
        let src = CbfSource::new(Network::Regtest, Some(path.clone())).unwrap();
        src.save(&src.lock());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn payments_count_once_synced_and_reorgs_are_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = CbfSource::state_path(dir.path(), Network::Regtest);
        let src = CbfSource::new(Network::Regtest, Some(path.clone())).unwrap();
        let s = script_for(&addr(), Network::Regtest).unwrap();
        src.watch(&s, &addr(), false);
        // Watching it again, or as an older order's address before any
        // scan has started, changes nothing.
        src.watch(&s, &addr(), true);
        assert!(src.tip_height().await.is_err());

        let b1 = block(1, vec![(s.clone(), 600)]);
        let b2 = block(2, vec![(s.clone(), 400)]);
        {
            let mut st = src.lock();
            st.apply_block(10, &b1);
            st.apply_block(11, &b2);
        }
        let history = BTreeMap::from([(10, b1.header), (11, b2.header)]);
        src.on_synced(&SyncUpdate {
            tip: HashCheckpoint::new(11, b2.block_hash()),
            recent_history: history,
        });
        assert_eq!(src.synced_height(), Some(11));
        assert_eq!(src.tip_height().await.unwrap(), 11);
        let (r, _) = src.received(&addr(), 1, 0).await.unwrap();
        assert_eq!(r.confirmed, 1_000);

        src.on_reorg(&[IndexedHeader {
            height: 11,
            header: b2.header,
        }]);
        assert_eq!(src.synced_height(), Some(10));
        assert_eq!(src.received(&addr(), 1, 0).await.unwrap().0.confirmed, 600);

        // What was saved survives a restart: the tip and the 600 sats.
        let again = CbfSource::new(Network::Regtest, Some(path)).unwrap();
        assert!(again.has_saved_tip());
        assert_eq!(again.lock().hits[&addr()].len(), 1);
    }

    #[tokio::test]
    async fn starting_needs_a_place_to_begin() {
        let main = CbfSource::new(Network::Bitcoin, None).unwrap();
        let e = main.start(&CbfConfig::default()).unwrap_err();
        assert!(e.contains("HASHU_ONCHAIN_CHECKPOINT"), "{e}");

        // A checkpoint, pinned peers and a proxy: the client starts (it
        // can't reach anyone here, which is fine).
        let (h, hash) = parse_checkpoint(
            "200000:000000000000000000010538edbfd2d5b809a33dd83f284aeea41c6d0d96968a",
        )
        .unwrap();
        let signet = CbfSource::new(Network::Signet, None).unwrap();
        signet
            .start(&CbfConfig {
                peers: parse_peers("127.0.0.1:1").unwrap(),
                socks5: Some("127.0.0.1:2".parse().unwrap()),
                checkpoint: Some((h, hash)),
            })
            .unwrap();
        assert_eq!(signet.inner.run_from.get(), Some(&200_000));
        // An older order's address added now asks for a rescan.
        let s = script_for(&addr(), Network::Regtest).unwrap();
        signet.watch(&s, &addr(), true);

        // Regtest starts from genesis; a saved tip resumes from there.
        let regtest = CbfSource::new(Network::Regtest, None).unwrap();
        regtest.start(&CbfConfig::default()).unwrap();
        assert_eq!(regtest.inner.run_from.get(), Some(&0));
        let resumed = CbfSource::new(Network::Regtest, None).unwrap();
        resumed.lock().headers.insert(42, block(9, vec![]).header);
        resumed.start(&CbfConfig::default()).unwrap();
        assert_eq!(resumed.inner.run_from.get(), Some(&42));
    }

    #[test]
    fn an_address_for_another_network_is_refused() {
        assert!(script_for(&addr(), Network::Bitcoin).is_err());
        assert!(script_for("not an address", Network::Regtest).is_err());
    }
}
