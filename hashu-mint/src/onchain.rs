//! On-chain Bitcoin payment rail: buy `TiH` by sending bitcoin to a fresh
//! address derived from the operator's xpub.
//!
//! cdk sees this as a payment backend registered for
//! `(TiH, PaymentMethod::Custom("btc"))` (cdk 0.18 reserves `onchain` for NUT-26):
//!
//! - **mint quote** (`create_incoming_payment_request`): the wallet asks for
//!   N `TiH`. A [`TihPricer`] (the Lightning rail's sats price) prices that
//!   in sats, and the quote gets its own receive address, the next unused
//!   one on the xpub's external chain (`<xpub>/0/i`). The quote's `request`
//!   is a BIP-21 URI (`bitcoin:<address>?amount=<btc>`) that any Bitcoin
//!   wallet scans; `extra_json` carries the same fields spelled out.
//! - **payment**: an [`AddressSource`] (Esplora by default) reports what
//!   each open quote's address has received. Once outputs worth at least
//!   the quoted sats are `confirmations` blocks deep, the quote settles and
//!   the backend emits `Event::PaymentReceived` with the amount **in TiH**.
//!
//! The mint only ever *receives* bitcoin: Hashu is a closed loop that sells
//! computation and never pays sats out, so every outgoing call is refused.
//! The mint never holds a private key either: the xpub derives addresses,
//! and the coins land in the operator's own wallet.
//!
//! **Gap limit.** Wallets that import an xpub stop looking after 20 unused
//! addresses in a row (BIP-44's gap limit). A quote that is never paid
//! leaves its address unused, so this rail keeps at most
//! [`DEFAULT_MAX_OPEN`] quotes waiting (unused addresses) at once. An
//! address is **never handed out twice**, even one nobody paid: whoever got
//! it first could otherwise watch the chain and see the next buyer's
//! payment. So abandoned orders do leave gaps, and once the longest run of
//! unused addresses reaches [`WALLET_GAP_LIMIT`] the rail warns the operator
//! to raise their wallet's gap limit (the mine itself still sees and
//! credits every payment). [`OnchainPayments::longest_unused_run`] reports
//! the run.
//!
//! **Epoch branches** (opt-in, [`OnchainConfig::epoch_branches`]). Orders
//! opened in difficulty epoch N (height / 2016) derive `<xpub>/N/i`
//! instead. Nothing on branch N can be older than height N × 2016, so a
//! wallet restoring it scans from there, and each epoch's payments sit on
//! their own branch for accounting. Stock wallets only scan `/0` and `/1`,
//! so the operator imports `wpkh(<xpub>/N/*)` per epoch to see the coins.
//! The gap limit holds per branch: a branch's unused run never exceeds the
//! open quotes on it.
//!
//! **Amounts.** Payment is matched by address, not by amount, so a buyer may
//! pay in several transactions. Paying more than the quote issues the
//! quoted `TiH` (the excess is the operator's to refund); paying less
//! leaves the quote unpaid until the rest arrives. Both are logged. On-chain
//! fees make small orders uneconomic for buyer and operator alike, so the
//! rail refuses quotes under `min_sats` (default [`DEFAULT_MIN_SATS`]).
//!
//! State (next index, abandoned indexes, open and settled quotes) is saved to a
//! JSON file after every change with [`OnchainPayments::with_persistence`],
//! so a restart neither forgets a quote nor hands its address to another
//! buyer. Remaining limit: [`EsploraSource`] trusts its Esplora server.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bitcoin::bip32::{ChildNumber, Xpub};
use bitcoin::secp256k1::{Secp256k1, VerifyOnly};
use bitcoin::{Address, Network, NetworkKind};
use cdk::cdk_payment::{
    CreateIncomingPaymentResponse, Error, Event, IncomingPaymentOptions, MakePaymentResponse,
    MintPayment, OutgoingPaymentOptions, PaymentIdentifier, PaymentQuoteResponse, SettingsResponse,
    WaitPaymentResponse,
};
use cdk::nuts::CurrencyUnit;
use cdk::Amount;
use futures::stream::{self, BoxStream};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use tokio::sync::{mpsc, Notify};

use crate::pricing::{PricingError, TihPricer};

/// Method name as it appears in mint requests and NUT-04 settings.
pub const METHOD: &str = "btc";

/// Default blocks a payment must be buried under. One block is the usual
/// merchant setting; operators selling large orders can ask for more.
pub const DEFAULT_CONFIRMATIONS: u64 = 1;

/// Default smallest order, in sats. Below this the buyer's network fee and
/// the operator's cost of later spending the coin outweigh the order.
pub const DEFAULT_MIN_SATS: u64 = 10_000;

/// Default number of unpaid quotes (unused addresses) at once: BIP-44's gap
/// limit, so a wallet that imports the xpub with default settings sees
/// every payment.
pub const DEFAULT_MAX_OPEN: usize = 20;

/// Default time a buyer has to send the payment. A payment seen before the
/// quote expires keeps it open until it confirms.
pub const DEFAULT_QUOTE_TTL: Duration = Duration::from_secs(60 * 60);

/// Default poll cadence. Each poll asks about every open quote's address.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// How long an expired quote with nothing sent stays matchable before it is
/// dropped, so a late payment still settles it. Its address is never reused.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a quote that received too little is watched for the rest
/// before it is dropped (its address is never reused).
const UNDERPAID_GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Gap limit most wallets use when scanning an xpub (BIP-44): this many
/// unused addresses in a row and they stop looking.
pub const WALLET_GAP_LIMIT: u32 = 20;

/// Outputs below this are dust: no wallet sends them.
const DUST_SATS: u64 = 546;

const SATS_PER_BTC: u64 = 100_000_000;

const TIH: &str = hashu_core::denom::UNIT_TIH;

fn tih_unit() -> CurrencyUnit {
    crate::melt::HashrateMelter::unit()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Format sats as a BTC decimal string, e.g. `12_345` -> `"0.00012345"`.
pub fn format_btc(sats: u64) -> String {
    format!("{}.{:08}", sats / SATS_PER_BTC, sats % SATS_PER_BTC)
}

/// Which script the xpub's addresses use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AddressKind {
    /// Native SegWit, `bc1q…` (BIP-84). The default for `xpub`/`zpub`.
    P2wpkh,
    /// Nested SegWit, `3…` (BIP-49). What `ypub` means.
    P2shP2wpkh,
    /// Legacy, `1…` (BIP-44).
    P2pkh,
    /// Taproot key path with no script tree, `bc1p…` (BIP-86).
    P2tr,
}

impl FromStr for AddressKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "p2wpkh" | "wpkh" | "segwit" | "bech32" => Ok(Self::P2wpkh),
            "p2sh-p2wpkh" | "sh-wpkh" | "p2sh" | "nested" => Ok(Self::P2shP2wpkh),
            "p2pkh" | "pkh" | "legacy" => Ok(Self::P2pkh),
            "p2tr" | "tr" | "taproot" => Ok(Self::P2tr),
            other => Err(format!(
                "unknown address type {other:?}; expected p2wpkh, p2sh-p2wpkh, p2pkh or p2tr"
            )),
        }
    }
}

impl AddressKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::P2wpkh => "p2wpkh",
            Self::P2shP2wpkh => "p2sh-p2wpkh",
            Self::P2pkh => "p2pkh",
            Self::P2tr => "p2tr",
        }
    }
}

/// SLIP-132 version bytes: `(prefix, is_mainnet, implied address kind)`.
/// `xpub`/`tpub` imply nothing; the caller's choice or native SegWit.
const VERSIONS: [([u8; 4], bool, Option<AddressKind>); 6] = [
    ([0x04, 0x88, 0xB2, 0x1E], true, None), // xpub
    (
        [0x04, 0x9D, 0x7C, 0xB2],
        true,
        Some(AddressKind::P2shP2wpkh),
    ), // ypub
    ([0x04, 0xB2, 0x47, 0x46], true, Some(AddressKind::P2wpkh)), // zpub
    ([0x04, 0x35, 0x87, 0xCF], false, None), // tpub
    (
        [0x04, 0x4A, 0x52, 0x62],
        false,
        Some(AddressKind::P2shP2wpkh),
    ), // upub
    ([0x04, 0x5F, 0x1C, 0xF6], false, Some(AddressKind::P2wpkh)), // vpub
];

const XPUB_VERSION: [u8; 4] = [0x04, 0x88, 0xB2, 0x1E];
const TPUB_VERSION: [u8; 4] = [0x04, 0x35, 0x87, 0xCF];

/// A watch-only account: an extended public key and the script its
/// addresses use. Derives receive addresses `<xpub>/0/i`.
#[derive(Clone)]
pub struct XpubAccount {
    xpub: Xpub,
    kind: AddressKind,
    network: Network,
    secp: Secp256k1<VerifyOnly>,
}

impl Debug for XpubAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("XpubAccount")
            .field("kind", &self.kind)
            .field("network", &self.network)
            .field("fingerprint", &self.xpub.fingerprint().to_string())
            .finish()
    }
}

impl XpubAccount {
    /// Parse an account key. Accepts `xpub`/`ypub`/`zpub` (mainnet) and
    /// `tpub`/`upub`/`vpub` (test networks), or a single-key output
    /// descriptor such as `wpkh([d34db33f/84'/0'/0']xpub…/0/*)#checksum`,
    /// `sh(wpkh(…))`, `pkh(…)` or `tr(…)`. The key must be the account key
    /// (the level above the receive chain); a trailing `/0/*` or
    /// `/<0;1>/*` in a descriptor is accepted and ignored.
    ///
    /// `kind` overrides the address type a prefix or descriptor implies;
    /// with neither, addresses are native SegWit (`p2wpkh`).
    /// `network` picks the test network for a test key (default Testnet4);
    /// a mainnet key with a test network, or the reverse, is an error.
    pub fn parse(
        s: &str,
        kind: Option<AddressKind>,
        network: Option<Network>,
    ) -> Result<Self, String> {
        let s = s.trim();
        let (key, desc_kind) = strip_descriptor(s)?;
        let bytes = bitcoin::base58::decode_check(key)
            .map_err(|e| format!("not an extended public key: {e}"))?;
        if bytes.len() != 78 {
            return Err(format!(
                "extended public key is {} bytes, expected 78",
                bytes.len()
            ));
        }
        let version: [u8; 4] = bytes[..4].try_into().expect("4 bytes");
        let Some((_, mainnet, prefix_kind)) = VERSIONS.iter().find(|(v, _, _)| *v == version)
        else {
            return Err(
                "unsupported key prefix: use an xpub, ypub, zpub, tpub, upub or vpub".into(),
            );
        };
        let mut canon = bytes.clone();
        canon[..4].copy_from_slice(if *mainnet {
            &XPUB_VERSION
        } else {
            &TPUB_VERSION
        });
        let xpub = Xpub::decode(&canon).map_err(|e| format!("bad extended public key: {e}"))?;
        let network = match (mainnet, network) {
            (true, None | Some(Network::Bitcoin)) => Network::Bitcoin,
            (true, Some(n)) => {
                return Err(format!("this is a mainnet key, but the network is {n}"));
            }
            (false, None) => Network::Testnet4,
            (false, Some(Network::Bitcoin)) => {
                return Err(
                    "this is a test-network key (tpub/upub/vpub), but the network is mainnet"
                        .into(),
                );
            }
            (false, Some(n)) => n,
        };
        let kind = kind
            .or(desc_kind)
            .or(*prefix_kind)
            .unwrap_or(AddressKind::P2wpkh);
        Ok(Self {
            xpub,
            kind,
            network,
            secp: Secp256k1::verification_only(),
        })
    }

    pub fn kind(&self) -> AddressKind {
        self.kind
    }

    pub fn network(&self) -> Network {
        self.network
    }

    /// The key's BIP-32 fingerprint, shown to operators so they can check
    /// it against their wallet.
    pub fn fingerprint(&self) -> String {
        self.xpub.fingerprint().to_string()
    }

    /// Short stable id of this account (key + script + network), used to
    /// keep each account's quote state in its own file.
    pub fn id(&self) -> String {
        let mut h = sha2::Sha256::new();
        h.update(self.xpub.encode());
        h.update(self.kind.as_str().as_bytes());
        h.update(self.network.to_string().as_bytes());
        hex::encode(&h.finalize()[..4])
    }

    /// Receive address `index` (`<xpub>/0/index`).
    pub fn address(&self, index: u32) -> Result<Address, String> {
        self.address_on(0, index)
    }

    /// Address `index` on unhardened branch `branch` (`<xpub>/branch/index`).
    /// Branch 0 is the receive chain; with epoch branches, branch N holds
    /// the orders opened in difficulty epoch N.
    pub fn address_on(&self, branch: u32, index: u32) -> Result<Address, String> {
        let path = [
            ChildNumber::from_normal_idx(branch).map_err(|e| e.to_string())?,
            ChildNumber::from_normal_idx(index).map_err(|e| e.to_string())?,
        ];
        let child = self
            .xpub
            .derive_pub(&self.secp, &path)
            .map_err(|e| e.to_string())?;
        let kind = NetworkKind::from(self.network);
        Ok(match self.kind {
            AddressKind::P2wpkh => Address::p2wpkh(&child.to_pub(), self.network),
            AddressKind::P2shP2wpkh => Address::p2shwpkh(&child.to_pub(), kind),
            AddressKind::P2pkh => Address::p2pkh(child.to_pub(), kind),
            AddressKind::P2tr => {
                Address::p2tr(&self.secp, child.to_x_only_pub(), None, self.network)
            }
        })
    }
}

/// The key inside a single-key descriptor, and the address type the
/// descriptor names. A bare key passes through.
fn strip_descriptor(s: &str) -> Result<(&str, Option<AddressKind>), String> {
    let s = s.split_once('#').map_or(s, |(d, _)| d).trim();
    let wrappers: [(&str, &str, AddressKind); 4] = [
        ("sh(wpkh(", "))", AddressKind::P2shP2wpkh),
        ("wpkh(", ")", AddressKind::P2wpkh),
        ("pkh(", ")", AddressKind::P2pkh),
        ("tr(", ")", AddressKind::P2tr),
    ];
    let (inner, kind) = match wrappers.iter().find(|(open, _, _)| s.starts_with(open)) {
        Some((open, close, kind)) => {
            let inner = s[open.len()..]
                .strip_suffix(close)
                .ok_or_else(|| format!("descriptor {s:?} is not closed"))?;
            (inner, Some(*kind))
        }
        None if s.contains('(') => {
            return Err(
                "only single-key descriptors are supported: wpkh(), sh(wpkh()), pkh() or tr()"
                    .into(),
            )
        }
        None => (s, None),
    };
    // Drop the key origin `[fingerprint/path]`.
    let inner = match inner.strip_prefix('[') {
        Some(rest) => rest
            .split_once(']')
            .map(|(_, k)| k)
            .ok_or("key origin `[` is not closed")?,
        None => inner,
    };
    // Drop the receive/change chain suffix; addresses are always /0/i.
    let key = match inner.split_once('/') {
        Some((key, path)) => {
            let ok = matches!(path, "0/*" | "<0;1>/*" | "{0,1}/*");
            if !ok {
                return Err(format!(
                    "descriptor path /{path} is not supported; give the account key with /0/* or /<0;1>/*"
                ));
            }
            key
        }
        None => inner,
    };
    Ok((key, kind))
}

/// What an address has received.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Received {
    /// Sats in outputs at least `confirmations` deep.
    pub confirmed: u64,
    /// Sats in outputs in the mempool or not yet deep enough.
    pub pending: u64,
}

impl Received {
    pub fn total(&self) -> u64 {
        self.confirmed + self.pending
    }
}

/// Source of what addresses have received.
#[async_trait]
pub trait AddressSource: Send + Sync + Debug {
    /// Sats received by `address` in blocks above height `after` (and in
    /// the mempool), split by whether `confirmations` blocks bury them, and
    /// the txid of the first paying transaction. Outputs at or below
    /// `after` predate the order and never count toward it.
    async fn received(
        &self,
        address: &str,
        confirmations: u64,
        after: u32,
    ) -> Result<(Received, Option<String>), Error>;

    /// Start watching `address` (whose output script is `script`). Called
    /// when a quote hands the address out, before the buyer can pay it, and
    /// with `existing` for quotes loaded after a restart. Sources that look
    /// addresses up on demand (Esplora) need not watch.
    fn watch(&self, _script: &bitcoin::ScriptBuf, _address: &str, _existing: bool) {}

    /// Height of the chain tip as this source knows it. Needed only for
    /// epoch branches, which derive from the current difficulty epoch.
    async fn tip_height(&self) -> Result<u32, Error> {
        Err(Error::Custom(
            "this payment source does not report the chain tip".into(),
        ))
    }
}

/// [`AddressSource`] over an Esplora REST API (`/blocks/tip/height`,
/// `/address/:address/txs`).
#[derive(Debug, Clone)]
pub struct EsploraSource {
    client: reqwest::Client,
    base: String,
}

impl EsploraSource {
    pub fn new(base: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .expect("reqwest client build"),
            base: base.into().trim_end_matches('/').to_string(),
        }
    }

    /// The last block before the current difficulty epoch, as
    /// `(height, hash)`: where the light client's first run starts (it
    /// scans strictly after). The mine sells nothing from before the
    /// current epoch, so no order can be older than that. Asks only for
    /// the chain tip and one block hash, never for an address.
    pub async fn epoch_checkpoint(&self) -> Result<(u32, bitcoin::BlockHash), Error> {
        let tip: u32 = self
            .get("/blocks/tip/height")
            .await?
            .text()
            .await
            .map_err(|e| Error::Custom(format!("esplora tip: {e}")))?
            .trim()
            .parse()
            .map_err(|e| Error::Custom(format!("esplora tip: {e}")))?;
        let height = epoch_checkpoint_height(tip);
        let hash = self
            .get(&format!("/block-height/{height}"))
            .await?
            .text()
            .await
            .map_err(|e| Error::Custom(format!("esplora block hash: {e}")))?
            .trim()
            .parse()
            .map_err(|e| Error::Custom(format!("esplora block hash: {e}")))?;
        Ok((height, hash))
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response, Error> {
        let url = format!("{}{path}", self.base);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| Error::Custom(format!("esplora {path}: {e}")))?;
        if !resp.status().is_success() {
            return Err(Error::Custom(format!("esplora {path}: {}", resp.status())));
        }
        Ok(resp)
    }
}

#[derive(Debug, Deserialize)]
struct EsploraTx {
    txid: String,
    status: EsploraStatus,
    vout: Vec<EsploraVout>,
}

#[derive(Debug, Deserialize)]
struct EsploraStatus {
    confirmed: bool,
    #[serde(default)]
    block_height: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct EsploraVout {
    #[serde(default)]
    scriptpubkey_address: Option<String>,
    value: u64,
}

/// Sum what `txs` pay to `address` above height `after`, given the tip.
fn sum_received(
    txs: &[EsploraTx],
    address: &str,
    tip: u64,
    confirmations: u64,
    after: u64,
) -> (Received, Option<String>) {
    let mut r = Received::default();
    let mut first: Option<(u64, &str)> = None;
    for tx in txs {
        let value: u64 = tx
            .vout
            .iter()
            .filter(|o| o.scriptpubkey_address.as_deref() == Some(address))
            .map(|o| o.value)
            .sum();
        if value == 0 || tx.status.block_height.is_some_and(|h| h <= after) {
            continue;
        }
        let depth = match (tx.status.confirmed, tx.status.block_height) {
            (true, Some(h)) if h <= tip => tip - h + 1,
            _ => 0,
        };
        if depth >= confirmations.max(1) {
            r.confirmed += value;
        } else {
            r.pending += value;
        }
        // Earliest by height; mempool transactions sort last.
        let order = tx.status.block_height.unwrap_or(u64::MAX);
        if first.is_none_or(|(h, _)| order < h) {
            first = Some((order, &tx.txid));
        }
    }
    (r, first.map(|(_, t)| t.to_string()))
}

#[async_trait]
impl AddressSource for EsploraSource {
    async fn received(
        &self,
        address: &str,
        confirmations: u64,
        after: u32,
    ) -> Result<(Received, Option<String>), Error> {
        let tip = u64::from(self.tip_height().await?);
        // The first page holds the mempool and the 25 newest confirmed
        // transactions: plenty for a fresh one-quote address.
        let txs: Vec<EsploraTx> = self
            .get(&format!("/address/{address}/txs"))
            .await?
            .json()
            .await
            .map_err(|e| Error::Custom(format!("esplora txs: {e}")))?;
        Ok(sum_received(
            &txs,
            address,
            tip,
            confirmations,
            u64::from(after),
        ))
    }

    async fn tip_height(&self) -> Result<u32, Error> {
        self.get("/blocks/tip/height")
            .await?
            .text()
            .await
            .map_err(|e| Error::Custom(format!("esplora tip: {e}")))?
            .trim()
            .parse()
            .map_err(|e| Error::Custom(format!("esplora tip: {e}")))
    }
}

/// Blocks per difficulty epoch.
const EPOCH_BLOCKS: u32 = 2016;

/// The height just before the difficulty epoch `tip` is in, so a scan
/// strictly after it starts with the epoch's first block.
pub fn epoch_checkpoint_height(tip: u32) -> u32 {
    (tip / EPOCH_BLOCKS * EPOCH_BLOCKS).saturating_sub(1)
}

/// The epoch branch for an order opened at `tip`: the difficulty epoch.
/// Epochs 0 and 1 would land on the receive and change chains, so they
/// are refused (only a fresh regtest chain is that young).
pub fn epoch_branch(tip: u32) -> Result<u32, Error> {
    let epoch = tip / EPOCH_BLOCKS;
    if epoch < 2 {
        return Err(Error::Custom(format!(
            "epoch branches need height {} or more (the tip is {tip}): epochs 0 and 1 are the receive and change chains",
            2 * EPOCH_BLOCKS
        )));
    }
    Ok(epoch)
}

/// Rail settings.
#[derive(Debug, Clone)]
pub struct OnchainConfig {
    pub confirmations: u64,
    pub min_sats: u64,
    pub max_open: usize,
    pub quote_ttl: Duration,
    pub poll_interval: Duration,
    pub grace: Duration,
    /// Derive each order's address on the branch of the difficulty epoch
    /// it opens in (`<xpub>/N/i`, N = height / 2016) instead of the
    /// receive chain (`<xpub>/0/i`). Each branch then has a known birthday,
    /// height N × 2016, but the operator's wallet must import one
    /// descriptor per epoch (`wpkh(<xpub>/N/*)`) to see the coins.
    pub epoch_branches: bool,
}

impl Default for OnchainConfig {
    fn default() -> Self {
        Self {
            confirmations: DEFAULT_CONFIRMATIONS,
            min_sats: DEFAULT_MIN_SATS,
            max_open: DEFAULT_MAX_OPEN,
            quote_ttl: DEFAULT_QUOTE_TTL,
            poll_interval: DEFAULT_POLL_INTERVAL,
            grace: DEFAULT_GRACE,
            epoch_branches: false,
        }
    }
}

/// Details of an on-chain mint quote, sent to the wallet as `extra_json`.
/// No field is called `amount`: cdk flattens `extra_json` into the NUT-04
/// quote, whose own `amount` is the TiH amount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnchainPaymentRequest {
    pub address: String,
    /// Sats to send (at least).
    pub amount_sats: u64,
    /// The same amount as a BTC decimal string.
    pub amount_btc: String,
    /// `TiH` issued once the payment confirms.
    pub amount_tih: u64,
    /// Blocks the payment must be buried under.
    pub confirmations: u64,
    /// `bitcoin`, `testnet4`, `signet`, …
    pub network: String,
    /// Unix time after which the quote takes no new payment.
    pub expiry: u64,
}

/// Where one open quote's payment stands, for the checkout page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct QuoteProgress {
    pub amount_sats: u64,
    pub received_sats: u64,
    pub confirmed_sats: u64,
    pub confirmations: u64,
    pub paid: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OpenQuote {
    id: String,
    /// Derivation branch: 0 (receive chain) or the epoch number.
    #[serde(default)]
    branch: u32,
    /// Chain tip when the quote opened. Only outputs in later blocks pay
    /// it, so an older payment to the same address (state lost, the xpub
    /// used elsewhere) can never settle a new order.
    #[serde(default)]
    opened_at: u32,
    index: u32,
    address: String,
    amount_sats: u64,
    amount_tih: u64,
    expires_at: u64,
    /// Last seen state of the address.
    #[serde(default)]
    received: u64,
    #[serde(default)]
    confirmed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Paid {
    amount_tih: u64,
    amount_sats: u64,
    address: String,
    /// `<txid>:<address>` of the first paying transaction. The address
    /// keeps it unique when one transaction pays several orders (cdk
    /// refuses a payment id twice).
    payment_id: String,
}

impl Paid {
    fn response(&self, id: &str) -> WaitPaymentResponse {
        WaitPaymentResponse {
            payment_identifier: PaymentIdentifier::CustomId(id.to_string()),
            payment_amount: Amount::new(self.amount_tih, tih_unit()),
            payment_id: self.payment_id.clone(),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    /// The account these indexes belong to ([`XpubAccount::id`]).
    #[serde(default)]
    account: String,
    /// First index never handed out.
    next_index: u32,
    /// Indexes handed out whose quotes were dropped with nothing ever
    /// sent. Never handed out again; kept to measure the unused run.
    #[serde(default, alias = "free")]
    abandoned: BTreeSet<u32>,
    /// Index bookkeeping of each epoch branch (`<xpub>/N/i`). Kept for
    /// good, so a branch never hands out an index twice.
    #[serde(default)]
    branches: BTreeMap<u32, Indexes>,
    /// Open quotes by lookup id.
    open: HashMap<String, OpenQuote>,
    /// Settled quotes by lookup id.
    paid: HashMap<String, Paid>,
}

impl State {
    fn load(path: &Path) -> Result<Self, Error> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| Error::Custom(format!("read {}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(Error::Custom(format!("read {}: {e}", path.display()))),
        }
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(&tmp, path)
    }

    /// The next index on `branch` never handed out. Indexes are never
    /// reused, so no buyer can learn another buyer's address.
    fn take_index(&mut self, branch: u32) -> u32 {
        let (next, _) = self.indexes(branch);
        let i = *next;
        *next += 1;
        i
    }

    /// Record that `index` on `branch` was dropped unused.
    fn abandon(&mut self, branch: u32, index: u32) {
        self.indexes(branch).1.insert(index);
    }

    fn indexes(&mut self, branch: u32) -> (&mut u32, &mut BTreeSet<u32>) {
        if branch == 0 {
            return (&mut self.next_index, &mut self.abandoned);
        }
        let b = self.branches.entry(branch).or_default();
        (&mut b.next_index, &mut b.abandoned)
    }

    /// Longest run of consecutive unused indexes (abandoned, or open with
    /// nothing received) on any branch: what a wallet's gap limit must
    /// cover to find every payment. Returns `(branch, run)`.
    fn longest_unused_run(&self) -> (u32, u32) {
        let mut unused: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
        unused.entry(0).or_default().extend(&self.abandoned);
        for (b, ix) in &self.branches {
            unused.entry(*b).or_default().extend(&ix.abandoned);
        }
        for q in self.open.values().filter(|q| q.received == 0) {
            unused.entry(q.branch).or_default().insert(q.index);
        }
        let mut best = (0, 0);
        for (b, set) in unused {
            let (mut run, mut prev) = (0u32, None::<u32>);
            for i in set {
                run = if prev.is_some_and(|p| p + 1 == i) {
                    run + 1
                } else {
                    1
                };
                prev = Some(i);
                if run > best.1 {
                    best = (b, run);
                }
            }
        }
        best
    }
}

/// Index bookkeeping of one epoch branch.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Indexes {
    next_index: u32,
    #[serde(default, alias = "free")]
    abandoned: BTreeSet<u32>,
}

#[derive(Debug)]
struct Inner {
    account: XpubAccount,
    pricer: Arc<dyn TihPricer>,
    source: Arc<dyn AddressSource>,
    cfg: OnchainConfig,
    state: Mutex<State>,
    persist: Option<PathBuf>,
    active: AtomicBool,
    stop: AtomicBool,
    cancel: Notify,
}

/// `onchain` mint backend. Cheap to clone; clones share state.
#[derive(Debug, Clone)]
pub struct OnchainPayments {
    inner: Arc<Inner>,
}

impl OnchainPayments {
    pub fn new(
        account: XpubAccount,
        pricer: Arc<dyn TihPricer>,
        source: Arc<dyn AddressSource>,
        cfg: OnchainConfig,
    ) -> Self {
        let state = State {
            account: account.id(),
            ..State::default()
        };
        Self {
            inner: Arc::new(Inner {
                account,
                pricer,
                source,
                cfg,
                state: Mutex::new(state),
                persist: None,
                active: AtomicBool::new(false),
                stop: AtomicBool::new(false),
                cancel: Notify::new(),
            }),
        }
    }

    /// Keep quote state in `path` (JSON), loading what is already there.
    /// Refuses a file written for a different xpub, which would hand out
    /// the wrong indexes. Call before sharing clones.
    pub fn with_persistence(self, path: impl Into<PathBuf>) -> Result<Self, Error> {
        let path = path.into();
        let mut state = State::load(&path)?;
        let id = self.inner.account.id();
        if state.account.is_empty() {
            state.account = id;
        } else if state.account != id {
            return Err(Error::Custom(format!(
                "{} holds quotes for a different xpub; move it aside to start over",
                path.display()
            )));
        }
        // Quotes still waiting from before the restart: watch their
        // addresses again, including blocks mined while the mint was down.
        for q in state.open.values() {
            if let Ok(a) = self.inner.account.address_on(q.branch, q.index) {
                self.inner
                    .source
                    .watch(&a.script_pubkey(), &q.address, true);
            }
        }
        let inner = Arc::try_unwrap(self.inner).expect("with_persistence before cloning");
        Ok(Self {
            inner: Arc::new(Inner {
                state: Mutex::new(state),
                persist: Some(path),
                ..inner
            }),
        })
    }

    /// The file name an account's state lives in: one per xpub, so a
    /// changed xpub starts fresh and the old file stays for reference.
    pub fn state_file_name(account: &XpubAccount) -> String {
        format!("onchain-{}-quotes.json", account.id())
    }

    fn save(&self, state: &State) {
        if let Some(path) = &self.inner.persist {
            if let Err(e) = state.save(path) {
                tracing::error!(path = %path.display(), "saving on-chain quotes failed: {e}");
            }
        }
    }

    pub fn unit() -> CurrencyUnit {
        tih_unit()
    }

    pub fn account(&self) -> &XpubAccount {
        &self.inner.account
    }

    pub fn config(&self) -> &OnchainConfig {
        &self.inner.cfg
    }

    /// Longest run of unused addresses in a row, `(branch, run)`. Keep the
    /// operator wallet's gap limit above `run`.
    pub fn longest_unused_run(&self) -> (u32, u32) {
        self.inner
            .state
            .lock()
            .expect("onchain state poisoned")
            .longest_unused_run()
    }

    /// The BIP-21 URI for paying `sats` to `address`.
    pub fn payment_uri(address: &str, sats: u64) -> String {
        format!("bitcoin:{address}?amount={}", format_btc(sats))
    }

    /// Progress of the open or settled quote paying to `address`.
    pub fn progress(&self, address: &str) -> Option<QuoteProgress> {
        let state = self.inner.state.lock().expect("onchain state poisoned");
        let conf = self.inner.cfg.confirmations;
        if let Some(q) = state.open.values().find(|q| q.address == address) {
            return Some(QuoteProgress {
                amount_sats: q.amount_sats,
                received_sats: q.received,
                confirmed_sats: q.confirmed,
                confirmations: conf,
                paid: false,
            });
        }
        state
            .paid
            .values()
            .find(|p| p.address == address)
            .map(|p| QuoteProgress {
                amount_sats: p.amount_sats,
                received_sats: p.amount_sats,
                confirmed_sats: p.amount_sats,
                confirmations: conf,
                paid: true,
            })
    }

    /// The chain tip a new quote opens at, and the branch it derives on:
    /// 0, or with epoch branches the tip's difficulty epoch. No quote
    /// opens without a tip, so every quote knows which blocks can pay it.
    async fn tip_and_branch(&self) -> Result<(u32, u32), Error> {
        let tip = self.inner.source.tip_height().await.map_err(|e| {
            Error::Custom(format!(
                "on-chain payments are not ready yet ({e}); try again shortly or pay over Lightning"
            ))
        })?;
        let branch = if self.inner.cfg.epoch_branches {
            epoch_branch(tip)?
        } else {
            0
        };
        Ok((tip, branch))
    }

    fn open_quote(
        &self,
        amount_tih: u64,
        tip: u32,
        branch: u32,
    ) -> Result<(String, OnchainPaymentRequest), Error> {
        if amount_tih == 0 {
            return Err(Error::Custom(PricingError::ZeroAmount.to_string()));
        }
        let sats = self
            .inner
            .pricer
            .price(amount_tih)
            .map_err(|e| Error::Custom(format!("pricing: {e}")))?;
        let min = self.inner.cfg.min_sats.max(DUST_SATS);
        if sats < min {
            return Err(Error::Custom(format!(
                "on-chain orders start at {min} sats (this one is {sats} sats); pay smaller orders over Lightning"
            )));
        }
        let now = now_secs();
        let expiry = now + self.inner.cfg.quote_ttl.as_secs();
        let id = hex::encode(rand::random::<[u8; 16]>());

        let mut state = self.inner.state.lock().expect("onchain state poisoned");
        let waiting = state.open.values().filter(|q| q.received == 0).count();
        if waiting >= self.inner.cfg.max_open {
            return Err(Error::Custom(
                "too many unpaid on-chain orders right now; try again later or pay over Lightning"
                    .into(),
            ));
        }
        let index = state.take_index(branch);
        let address = match self.inner.account.address_on(branch, index) {
            Ok(a) => {
                // Watch before the buyer sees it, so no block can slip by.
                self.inner
                    .source
                    .watch(&a.script_pubkey(), &a.to_string(), false);
                a.to_string()
            }
            Err(e) => {
                state.abandon(branch, index);
                return Err(Error::Custom(format!(
                    "derive address {branch}/{index}: {e}"
                )));
            }
        };
        state.open.insert(
            id.clone(),
            OpenQuote {
                id: id.clone(),
                branch,
                opened_at: tip,
                index,
                address: address.clone(),
                amount_sats: sats,
                amount_tih,
                expires_at: expiry,
                received: 0,
                confirmed: 0,
            },
        );
        self.save(&state);
        drop(state);
        tracing::info!(quote = %id, path = %format!("{branch}/{index}"), %address, sats, tih = amount_tih, "on-chain quote opened");
        Ok((
            id,
            OnchainPaymentRequest {
                address,
                amount_sats: sats,
                amount_btc: format_btc(sats),
                amount_tih,
                confirmations: self.inner.cfg.confirmations,
                network: self.inner.account.network().to_string(),
                expiry,
            },
        ))
    }

    /// Check every open quote's address once. Returns newly settled
    /// payments. A failed lookup leaves that quote for the next poll.
    pub async fn poll_once(&self) -> Result<Vec<WaitPaymentResponse>, Error> {
        let open: Vec<(String, String, u32)> = {
            let state = self.inner.state.lock().expect("onchain state poisoned");
            state
                .open
                .values()
                .map(|q| (q.id.clone(), q.address.clone(), q.opened_at))
                .collect()
        };
        let mut seen = Vec::with_capacity(open.len());
        let mut last_err = None;
        for (id, address, after) in open {
            match self
                .inner
                .source
                .received(&address, self.inner.cfg.confirmations, after)
                .await
            {
                Ok(r) => seen.push((id, r)),
                Err(e) => last_err = Some(e),
            }
        }
        let settled = self.apply(seen, now_secs());
        match (settled.is_empty(), last_err) {
            (true, Some(e)) => Err(e),
            _ => Ok(settled),
        }
    }

    /// Record what each address received, settle paid quotes and retire
    /// stale ones.
    fn apply(
        &self,
        seen: Vec<(String, (Received, Option<String>))>,
        now: u64,
    ) -> Vec<WaitPaymentResponse> {
        let mut state = self.inner.state.lock().expect("onchain state poisoned");
        let mut settled = Vec::new();
        for (id, (r, txid)) in seen {
            let Some(q) = state.open.get_mut(&id) else {
                continue;
            };
            if r.total() > q.received {
                tracing::info!(quote = %id, address = %q.address, received = r.total(), "on-chain payment seen");
            }
            // An address only ever gains outputs; a reorg or a dropped
            // mempool tx can lower these, which is fine to show.
            q.received = r.total();
            q.confirmed = r.confirmed;
            if r.confirmed < q.amount_sats {
                continue;
            }
            let q = state.open.remove(&id).expect("present");
            if r.confirmed > q.amount_sats {
                tracing::warn!(quote = %id, address = %q.address, paid = r.confirmed, quoted = q.amount_sats, "on-chain quote overpaid; refund the excess by hand");
            }
            let paid = Paid {
                amount_tih: q.amount_tih,
                amount_sats: q.amount_sats,
                address: q.address.clone(),
                payment_id: format!("{}:{}", txid.as_deref().unwrap_or("unknown"), q.address),
            };
            tracing::info!(quote = %id, tih = q.amount_tih, address = %q.address, tx = %paid.payment_id, "on-chain quote paid");
            settled.push(paid.response(&id));
            state.paid.insert(id, paid);
        }
        // Retire quotes past their grace. Their addresses are never handed
        // out again, paid or not.
        let grace = self.inner.cfg.grace.as_secs();
        let mut released = Vec::new();
        state.open.retain(|_, q| {
            if q.expires_at + grace > now {
                return true;
            }
            if q.received == 0 {
                released.push((q.branch, q.index));
                return false;
            }
            if q.expires_at + UNDERPAID_GRACE.as_secs() > now {
                return true;
            }
            tracing::warn!(quote = %q.id, address = %q.address, received = q.received, quoted = q.amount_sats, "on-chain quote underpaid and abandoned; refund by hand");
            false
        });
        let before = state.longest_unused_run().1;
        for (branch, index) in released {
            state.abandon(branch, index);
        }
        let (branch, run) = state.longest_unused_run();
        if run >= WALLET_GAP_LIMIT && run > before {
            tracing::warn!(branch, unused_in_a_row = run, "abandoned on-chain orders left {run} unused addresses in a row: set your wallet's gap limit above {run} or it may miss later payments (the mine still credits them)");
        }
        self.save(&state);
        settled
    }
}

#[async_trait]
impl MintPayment for OnchainPayments {
    type Err = Error;

    async fn get_settings(&self) -> Result<SettingsResponse, Self::Err> {
        let mut custom = HashMap::new();
        custom.insert(
            METHOD.to_string(),
            serde_json::json!({
                "network": self.inner.account.network().to_string(),
                "confirmations": self.inner.cfg.confirmations,
                "min_sats": self.inner.cfg.min_sats.max(DUST_SATS),
            })
            .to_string(),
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
        options: IncomingPaymentOptions,
    ) -> Result<CreateIncomingPaymentResponse, Self::Err> {
        let IncomingPaymentOptions::Custom(custom) = options else {
            return Err(Error::UnsupportedPaymentOption);
        };
        if custom.method != METHOD {
            return Err(Error::UnsupportedPaymentOption);
        }
        let Some(amount) = custom.amount.as_ref() else {
            return Err(Error::Custom(
                "an on-chain quote must name an amount".into(),
            ));
        };
        if *amount.unit() != tih_unit() {
            return Err(Error::UnsupportedUnit);
        }
        let (tip, branch) = self.tip_and_branch().await?;
        let (id, req) = self.open_quote(amount.value(), tip, branch)?;
        Ok(CreateIncomingPaymentResponse {
            request_lookup_id: PaymentIdentifier::CustomId(id),
            request: Self::payment_uri(&req.address, req.amount_sats),
            expiry: Some(req.expiry),
            extra_json: Some(serde_json::to_value(&req).map_err(|e| Error::Custom(e.to_string()))?),
        })
    }

    async fn get_payment_quote(
        &self,
        _unit: &CurrencyUnit,
        _options: OutgoingPaymentOptions,
    ) -> Result<PaymentQuoteResponse, Self::Err> {
        // Closed loop: the mint never pays bitcoin out.
        Err(Error::UnsupportedPaymentOption)
    }

    async fn make_payment(
        &self,
        _unit: &CurrencyUnit,
        _options: OutgoingPaymentOptions,
    ) -> Result<MakePaymentResponse, Self::Err> {
        Err(Error::UnsupportedPaymentOption)
    }

    async fn wait_payment_event(&self) -> Result<BoxStream<'static, Event>, Self::Err> {
        let (tx, rx) = mpsc::channel::<Event>(64);
        let this = self.clone();
        this.inner.stop.store(false, Ordering::SeqCst);
        this.inner.active.store(true, Ordering::SeqCst);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(this.inner.cfg.poll_interval);
            loop {
                tokio::select! {
                    _ = this.inner.cancel.notified() => break,
                    _ = tick.tick() => {}
                }
                if this.inner.stop.load(Ordering::SeqCst) {
                    break;
                }
                match this.poll_once().await {
                    Ok(settled) => {
                        for resp in settled {
                            if tx.send(Event::PaymentReceived(resp)).await.is_err() {
                                this.inner.active.store(false, Ordering::SeqCst);
                                return;
                            }
                        }
                    }
                    Err(e) => tracing::warn!("on-chain poll failed: {e}"),
                }
            }
            this.inner.active.store(false, Ordering::SeqCst);
        });
        Ok(Box::pin(stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|ev| (ev, rx))
        })))
    }

    fn is_payment_event_stream_active(&self) -> bool {
        self.inner.active.load(Ordering::SeqCst)
    }

    fn cancel_payment_event_stream(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.cancel.notify_waiters();
    }

    async fn check_incoming_payment_status(
        &self,
        payment_identifier: &PaymentIdentifier,
    ) -> Result<Vec<WaitPaymentResponse>, Self::Err> {
        let PaymentIdentifier::CustomId(id) = payment_identifier else {
            return Ok(Vec::new());
        };
        let state = self.inner.state.lock().expect("onchain state poisoned");
        Ok(state
            .paid
            .get(id)
            .map(|p| p.response(id))
            .into_iter()
            .collect())
    }

    async fn check_outgoing_payment(
        &self,
        _payment_identifier: &PaymentIdentifier,
    ) -> Result<MakePaymentResponse, Self::Err> {
        Err(Error::UnsupportedPaymentOption)
    }
}

/// Wraps an msat pricer (supplier asks) to bill whole sats, rounded up.
#[derive(Debug)]
pub struct MsatToSats(pub Arc<dyn TihPricer>);

impl TihPricer for MsatToSats {
    fn price(&self, amount_tih: u64) -> Result<u64, PricingError> {
        Ok(self.0.price(amount_tih)?.div_ceil(1000).max(1))
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn a_minimal_source_neither_watches_nor_knows_the_tip() {
        #[derive(Debug)]
        struct Bare;
        #[async_trait]
        impl AddressSource for Bare {
            async fn received(
                &self,
                _: &str,
                _: u64,
                _: u32,
            ) -> Result<(Received, Option<String>), Error> {
                Ok((Received::default(), None))
            }
        }
        Bare.watch(&bitcoin::ScriptBuf::new(), "a", false);
        assert!(Bare.tip_height().await.is_err());
        assert_eq!(OnchainPayments::unit(), tih_unit());
    }

    use super::*;
    use cdk::cdk_payment::CustomIncomingPaymentOptions;
    use futures::StreamExt;

    // BIP-84/86/49 test vectors: seed of "abandon abandon … about".
    const SEED: &str = "5eb00bbddcf069084889a8ab9155568165f5c453ccb85e70811aaed6f6da5fc19a5ac40b389cd370d086206dec8aa6c43daea6690f20ad3d8d48b2d2ce9e38e4";
    const ZPUB_ADDR0: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
    const ZPUB_ADDR1: &str = "bc1qnjg0jd8228aq7egyzacy8cys3knf9xvrerkf9g";
    const XPUB86_ADDR0: &str = "bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr";
    const TPUB49_ADDR0: &str = "2Mww8dCYPUpKHofjgcXcBCEGmniw9CoaiD2";

    /// The account key at `path` of the vector seed, with `version` bytes.
    fn key(path: &str, test: bool, version: [u8; 4]) -> String {
        use bitcoin::bip32::{DerivationPath, Xpriv};
        let secp = Secp256k1::new();
        let net = if test {
            NetworkKind::Test
        } else {
            NetworkKind::Main
        };
        let master = Xpriv::new_master(net, &hex::decode(SEED).unwrap()).unwrap();
        let path: DerivationPath = path.parse().unwrap();
        let xpub = Xpub::from_priv(&secp, &master.derive_priv(&secp, &path).unwrap());
        let mut b = xpub.encode().to_vec();
        b[..4].copy_from_slice(&version);
        bitcoin::base58::encode_check(&b)
    }

    fn zpub() -> String {
        key("m/84'/0'/0'", false, [0x04, 0xB2, 0x47, 0x46])
    }
    fn xpub86() -> String {
        key("m/86'/0'/0'", false, XPUB_VERSION)
    }
    fn tpub49() -> String {
        key("m/49'/1'/0'", true, TPUB_VERSION)
    }
    fn upub() -> String {
        key("m/49'/1'/0'", true, [0x04, 0x4A, 0x52, 0x62])
    }

    #[test]
    fn address_kinds_by_any_common_name() {
        for (name, kind) in [
            ("wpkh", AddressKind::P2wpkh),
            ("Bech32", AddressKind::P2wpkh),
            ("sh_wpkh", AddressKind::P2shP2wpkh),
            ("nested", AddressKind::P2shP2wpkh),
            ("legacy", AddressKind::P2pkh),
            ("taproot", AddressKind::P2tr),
        ] {
            let k: AddressKind = name.parse().unwrap();
            assert_eq!(k, kind);
            assert_eq!(k.as_str().parse::<AddressKind>().unwrap(), kind);
        }
        assert!("p2wsh"
            .parse::<AddressKind>()
            .unwrap_err()
            .contains("p2wsh"));
        let acct = XpubAccount::parse(&zpub(), None, None).unwrap();
        let dbg = format!("{acct:?}");
        assert!(
            dbg.contains("P2wpkh") && dbg.contains("fingerprint"),
            "{dbg}"
        );
        // Not a key at all, or a key of the wrong length or prefix.
        assert!(XpubAccount::parse("hello", None, None).is_err());
        let short = bitcoin::base58::encode_check(&[0u8; 10]);
        assert!(XpubAccount::parse(&short, None, None)
            .unwrap_err()
            .contains("expected 78"));
        let mut b = bitcoin::base58::decode_check(&zpub()).unwrap();
        b[..4].copy_from_slice(&[1, 2, 3, 4]);
        let odd = bitcoin::base58::encode_check(&b);
        assert!(XpubAccount::parse(&odd, None, None)
            .unwrap_err()
            .contains("unsupported key prefix"));
    }

    #[tokio::test]
    async fn esplora_checkpoint_is_the_block_before_the_epoch() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let hash = "000000000000000000017c0c4e2a3fd3d4b5d2a1cc4b8a3ef1a3b0c0de0f1e2d";
        Mock::given(method("GET"))
            .and(path("/blocks/tip/height"))
            .respond_with(ResponseTemplate::new(200).set_body_string("20260\n"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/block-height/20159"))
            .respond_with(ResponseTemplate::new(200).set_body_string(hash))
            .mount(&server)
            .await;
        let src = EsploraSource::new(format!("{}/", server.uri()));
        let (h, got) = src.epoch_checkpoint().await.unwrap();
        assert_eq!(h, 20159);
        assert_eq!(got.to_string(), hash);
        // A bad answer, or none, is an error.
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/blocks/tip/height"))
            .respond_with(ResponseTemplate::new(200).set_body_string("tall"))
            .mount(&server)
            .await;
        assert!(src.epoch_checkpoint().await.is_err());
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/blocks/tip/height"))
            .respond_with(ResponseTemplate::new(200).set_body_string("20260"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/block-height/20159"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not a hash"))
            .mount(&server)
            .await;
        assert!(src.epoch_checkpoint().await.is_err());
        server.reset().await;
        assert!(src
            .epoch_checkpoint()
            .await
            .unwrap_err()
            .to_string()
            .contains("404"));
    }

    #[derive(Debug, Default)]
    struct FakeSource {
        by_address: Mutex<HashMap<String, Received>>,
        asked: Mutex<Vec<String>>,
        /// One txid for every address: a batch payment.
        txid: Mutex<Option<String>>,
        /// `(address, existing)` per `watch` call.
        watched: Mutex<Vec<(String, bool)>>,
        /// Chain tip for epoch branches; `None` reports no tip.
        tip: Mutex<Option<u32>>,
    }

    impl FakeSource {
        fn with_tip() -> Self {
            let s = Self::default();
            *s.tip.lock().unwrap() = Some(100_000);
            s
        }

        fn set(&self, addr: &str, confirmed: u64, pending: u64) {
            self.by_address
                .lock()
                .unwrap()
                .insert(addr.into(), Received { confirmed, pending });
        }
    }

    #[async_trait]
    impl AddressSource for FakeSource {
        async fn received(
            &self,
            address: &str,
            _confirmations: u64,
            _after: u32,
        ) -> Result<(Received, Option<String>), Error> {
            self.asked.lock().unwrap().push(address.into());
            let r = self
                .by_address
                .lock()
                .unwrap()
                .get(address)
                .copied()
                .unwrap_or_default();
            let txid = self.txid.lock().unwrap().clone();
            Ok((
                r,
                (r.total() > 0).then(|| txid.unwrap_or_else(|| format!("tx-{address}"))),
            ))
        }

        fn watch(&self, script: &bitcoin::ScriptBuf, address: &str, existing: bool) {
            let a = Address::from_script(script, Network::Bitcoin).unwrap();
            assert_eq!(a.to_string(), address);
            self.watched
                .lock()
                .unwrap()
                .push((address.into(), existing));
        }

        async fn tip_height(&self) -> Result<u32, Error> {
            self.tip
                .lock()
                .unwrap()
                .ok_or_else(|| Error::Custom("no tip".into()))
        }
    }

    /// 10 sats per TiH, so amounts stay readable.
    #[derive(Debug)]
    struct TenSats;
    impl TihPricer for TenSats {
        fn price(&self, tih: u64) -> Result<u64, PricingError> {
            Ok(tih * 10)
        }
    }

    fn account() -> XpubAccount {
        XpubAccount::parse(&zpub(), None, None).unwrap()
    }

    fn backend(cfg: OnchainConfig) -> (OnchainPayments, Arc<FakeSource>) {
        let src = Arc::new(FakeSource::default());
        *src.tip.lock().unwrap() = Some(100_000);
        let p = OnchainPayments::new(account(), Arc::new(TenSats), src.clone(), cfg);
        (p, src)
    }

    fn small() -> OnchainConfig {
        OnchainConfig {
            min_sats: 1_000,
            ..OnchainConfig::default()
        }
    }

    fn mint_opts(tih: u64) -> IncomingPaymentOptions {
        IncomingPaymentOptions::Custom(Box::new(CustomIncomingPaymentOptions {
            method: METHOD.to_string(),
            description: None,
            amount: Some(Amount::new(tih, tih_unit())),
            unix_expiry: None,
            extra_json: None,
            quote_id: cdk::mint::QuoteId::new(),
            pubkey: None,
        }))
    }

    fn details(r: &CreateIncomingPaymentResponse) -> OnchainPaymentRequest {
        serde_json::from_value(r.extra_json.clone().unwrap()).unwrap()
    }

    #[test]
    fn derives_bip84_bip86_and_bip49_vectors() {
        let a = account();
        assert_eq!(a.network(), Network::Bitcoin);
        assert_eq!(a.kind(), AddressKind::P2wpkh);
        assert_eq!(a.address(0).unwrap().to_string(), ZPUB_ADDR0);
        assert_eq!(a.address(1).unwrap().to_string(), ZPUB_ADDR1);

        let tr = XpubAccount::parse(&xpub86(), Some(AddressKind::P2tr), None).unwrap();
        assert_eq!(tr.address(0).unwrap().to_string(), XPUB86_ADDR0);
        // The same key as a descriptor needs no override.
        let desc = format!("tr([73c5da0a/86'/0'/0']{}/0/*)#abcdefgh", xpub86());
        let tr2 = XpubAccount::parse(&desc, None, None).unwrap();
        assert_eq!(tr2.address(0).unwrap().to_string(), XPUB86_ADDR0);

        let nested = XpubAccount::parse(&upub(), None, Some(Network::Testnet)).unwrap();
        assert_eq!(nested.kind(), AddressKind::P2shP2wpkh);
        assert_eq!(nested.address(0).unwrap().to_string(), TPUB49_ADDR0);
        let tpub = XpubAccount::parse(
            &tpub49(),
            Some(AddressKind::P2shP2wpkh),
            Some(Network::Testnet),
        )
        .unwrap();
        assert_eq!(tpub.address(0).unwrap().to_string(), TPUB49_ADDR0);
    }

    #[test]
    fn rejects_bad_keys_and_mismatched_networks() {
        assert!(XpubAccount::parse("xpub-nope", None, None).is_err());
        assert!(XpubAccount::parse(&zpub(), None, Some(Network::Testnet4)).is_err());
        assert!(XpubAccount::parse(&upub(), None, Some(Network::Bitcoin)).is_err());
        // A test key defaults to Testnet4, the prototype's network.
        assert_eq!(
            XpubAccount::parse(&upub(), None, None).unwrap().network(),
            Network::Testnet4
        );
        assert!(XpubAccount::parse(&format!("wsh(multi(1,{}))", zpub()), None, None).is_err());
        assert!(XpubAccount::parse(&format!("wpkh({}/1/*)", zpub()), None, None).is_err());
        assert!(XpubAccount::parse(&format!("wpkh({}/<0;1>/*)", zpub()), None, None).is_ok());
    }

    #[test]
    fn first_scan_starts_at_the_current_epoch() {
        // 978,107 is in epoch 485 (977,760..979,775): scan from 977,760.
        assert_eq!(epoch_checkpoint_height(978_107), 977_759);
        assert_eq!(epoch_checkpoint_height(977_760), 977_759);
        assert_eq!(epoch_checkpoint_height(977_759), 975_743);
        assert_eq!(epoch_checkpoint_height(5), 0);
    }

    #[test]
    fn btc_formats_and_uri() {
        assert_eq!(format_btc(12_345), "0.00012345");
        assert_eq!(format_btc(150_000_000), "1.50000000");
        assert_eq!(
            OnchainPayments::payment_uri("bc1qx", 10_000),
            "bitcoin:bc1qx?amount=0.00010000"
        );
    }

    #[test]
    fn esplora_txs_sum_by_depth() {
        let txs: Vec<EsploraTx> = serde_json::from_value(serde_json::json!([
            { "txid": "m", "status": { "confirmed": false }, "vout": [
                { "scriptpubkey_address": "a", "value": 300 } ] },
            { "txid": "c2", "status": { "confirmed": true, "block_height": 100 }, "vout": [
                { "scriptpubkey_address": "a", "value": 200 },
                { "scriptpubkey_address": "b", "value": 999 } ] },
            { "txid": "c1", "status": { "confirmed": true, "block_height": 90 }, "vout": [
                { "scriptpubkey_address": "a", "value": 100 },
                { "value": 5 } ] }
        ]))
        .unwrap();
        // Tip 100: c2 has 1 confirmation, c1 has 11.
        let (r, first) = sum_received(&txs, "a", 100, 1, 0);
        assert_eq!((r.confirmed, r.pending), (300, 300));
        assert_eq!(first.as_deref(), Some("c1"));
        let (r, _) = sum_received(&txs, "a", 100, 2, 0);
        assert_eq!((r.confirmed, r.pending), (100, 500));
        // An order opened at height 90 ignores c1, which predates it.
        let (r, first) = sum_received(&txs, "a", 100, 1, 90);
        assert_eq!((r.confirmed, r.pending), (200, 300));
        assert_eq!(first.as_deref(), Some("c2"));
    }

    #[tokio::test]
    async fn each_quote_gets_a_fresh_address_and_settles_in_tih() {
        let (p, src) = backend(small());
        let r1 = p
            .create_incoming_payment_request(mint_opts(200))
            .await
            .unwrap();
        let r2 = p
            .create_incoming_payment_request(mint_opts(300))
            .await
            .unwrap();
        let (d1, d2) = (details(&r1), details(&r2));
        // Each address is watched before the quote comes back.
        assert_eq!(
            *src.watched.lock().unwrap(),
            vec![
                (ZPUB_ADDR0.to_string(), false),
                (ZPUB_ADDR1.to_string(), false)
            ]
        );
        assert_eq!(d1.address, ZPUB_ADDR0);
        assert_eq!(d2.address, ZPUB_ADDR1);
        assert_eq!(d1.amount_sats, 2_000);
        assert_eq!(
            r1.request,
            "bitcoin:".to_string() + ZPUB_ADDR0 + "?amount=0.00002000"
        );
        // cdk flattens extra_json into the quote: no second `amount`.
        assert!(r1.extra_json.as_ref().unwrap().get("amount").is_none());

        // In the mempool: progress shows it, nothing settles.
        src.set(ZPUB_ADDR0, 0, 2_000);
        assert!(p.poll_once().await.unwrap().is_empty());
        let prog = p.progress(ZPUB_ADDR0).unwrap();
        assert_eq!((prog.received_sats, prog.confirmed_sats), (2_000, 0));

        // Underpaid but confirmed: still nothing.
        src.set(ZPUB_ADDR1, 2_999, 0);
        // Confirmed in full (two payments summed): settles for TiH.
        src.set(ZPUB_ADDR0, 2_000, 0);
        let settled = p.poll_once().await.unwrap();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].payment_identifier, r1.request_lookup_id);
        assert_eq!(settled[0].payment_amount, Amount::new(200, tih_unit()));
        assert_eq!(
            settled[0].payment_id,
            format!("tx-{ZPUB_ADDR0}:{ZPUB_ADDR0}")
        );
        assert_eq!(
            p.check_incoming_payment_status(&r1.request_lookup_id)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(p.progress(ZPUB_ADDR0).unwrap().paid);
        // The paid address is no longer polled.
        src.asked.lock().unwrap().clear();
        p.poll_once().await.unwrap();
        assert_eq!(*src.asked.lock().unwrap(), vec![ZPUB_ADDR1.to_string()]);
    }

    #[tokio::test]
    async fn refuses_small_orders_and_wrong_method_or_unit() {
        let (p, _) = backend(OnchainConfig::default());
        // 999 TiH = 9,990 sats, under the 10,000 default.
        let e = p
            .create_incoming_payment_request(mint_opts(999))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("10000 sats"), "{e}");
        assert!(p
            .create_incoming_payment_request(mint_opts(1_000))
            .await
            .is_ok());
        let mut other = mint_opts(2_000);
        if let IncomingPaymentOptions::Custom(c) = &mut other {
            c.method = "usdt".into();
        }
        assert!(p.create_incoming_payment_request(other).await.is_err());
        let mut sat = mint_opts(2_000);
        if let IncomingPaymentOptions::Custom(c) = &mut sat {
            c.amount = Some(Amount::new(2_000, CurrencyUnit::Sat));
        }
        assert!(p.create_incoming_payment_request(sat).await.is_err());
        // A configured minimum below dust is raised to dust.
        let (p, _) = backend(OnchainConfig {
            min_sats: 1,
            ..OnchainConfig::default()
        });
        assert!(p
            .create_incoming_payment_request(mint_opts(54))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn open_quotes_are_capped_and_addresses_are_never_reused() {
        let (p, src) = backend(OnchainConfig {
            max_open: 3,
            ..small()
        });
        let mut addrs = Vec::new();
        for _ in 0..3 {
            let r = p
                .create_incoming_payment_request(mint_opts(100))
                .await
                .unwrap();
            addrs.push(details(&r).address);
        }
        assert!(p
            .create_incoming_payment_request(mint_opts(100))
            .await
            .is_err());
        // A quote with a payment seen no longer counts as an unused address.
        src.set(&addrs[1], 0, 500);
        p.poll_once().await.unwrap();
        let r = p
            .create_incoming_payment_request(mint_opts(100))
            .await
            .unwrap();
        assert_eq!(
            details(&r).address,
            account().address(3).unwrap().to_string()
        );

        // Unused so far: 0, 2, 3 open with nothing received; 1 has a payment.
        assert_eq!(p.longest_unused_run(), (0, 2));
        // Everything expires past its grace. No address is handed out
        // again, not even the untouched ones (0, 2 and 3): whoever opened
        // those could watch them for the next buyer's payment.
        let later = now_secs() + DEFAULT_QUOTE_TTL.as_secs() + DEFAULT_GRACE.as_secs() + 1;
        p.apply(Vec::new(), later);
        let next: Vec<String> = {
            let mut v = Vec::new();
            for _ in 0..3 {
                let r = p
                    .create_incoming_payment_request(mint_opts(100))
                    .await
                    .unwrap();
                v.push(details(&r).address);
            }
            v
        };
        let a = account();
        assert_eq!(
            next,
            (4..7)
                .map(|i| a.address(i).unwrap().to_string())
                .collect::<Vec<_>>()
        );
        assert!(!next.contains(&addrs[0]) && !next.contains(&addrs[2]));
        // 2, 3 (abandoned) and 4, 5, 6 (open) are unused in a row.
        assert_eq!(p.longest_unused_run(), (0, 5));
        let r = p.create_incoming_payment_request(mint_opts(100)).await;
        assert!(r.is_err(), "cap counts the reissued quotes too");
    }

    #[tokio::test]
    async fn epoch_branches_derive_from_the_tips_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("q.json");
        let cfg = OnchainConfig {
            epoch_branches: true,
            max_open: 2,
            ..small()
        };
        let src = Arc::new(FakeSource::default());
        let p = OnchainPayments::new(account(), Arc::new(TenSats), src.clone(), cfg.clone())
            .with_persistence(&path)
            .unwrap();
        // No tip yet: no quote, rather than a guess at the branch.
        assert!(p
            .create_incoming_payment_request(mint_opts(100))
            .await
            .is_err());

        // Height 978,107 is epoch 485: addresses 485/0, 485/1.
        *src.tip.lock().unwrap() = Some(978_107);
        let mut addrs = Vec::new();
        for _ in 0..2 {
            let r = p
                .create_incoming_payment_request(mint_opts(100))
                .await
                .unwrap();
            addrs.push(details(&r).address);
        }
        let a = account();
        assert_eq!(addrs[0], a.address_on(485, 0).unwrap().to_string());
        assert_eq!(addrs[1], a.address_on(485, 1).unwrap().to_string());
        assert_ne!(addrs[0], a.address(0).unwrap().to_string());
        // The gap cap still holds across branches.
        *src.tip.lock().unwrap() = Some(979_776); // epoch 486
        assert!(p
            .create_incoming_payment_request(mint_opts(100))
            .await
            .is_err());

        // A new epoch starts its own branch at index 0.
        src.set(&addrs[1], 1_000, 0);
        p.poll_once().await.unwrap();
        let later = now_secs() + DEFAULT_QUOTE_TTL.as_secs() + DEFAULT_GRACE.as_secs() + 1;
        p.apply(Vec::new(), later);
        let r = p
            .create_incoming_payment_request(mint_opts(100))
            .await
            .unwrap();
        assert_eq!(
            details(&r).address,
            a.address_on(486, 0).unwrap().to_string()
        );
        drop(p);

        // After a restart the open quote is watched again on its branch,
        // and branch 486 carries on from index 1.
        let src2 = Arc::new(FakeSource::with_tip());
        *src2.tip.lock().unwrap() = Some(979_800);
        let p = OnchainPayments::new(account(), Arc::new(TenSats), src2.clone(), cfg)
            .with_persistence(&path)
            .unwrap();
        assert_eq!(
            src2.watched.lock().unwrap().as_slice(),
            &[(a.address_on(486, 0).unwrap().to_string(), true)]
        );
        let r = p
            .create_incoming_payment_request(mint_opts(100))
            .await
            .unwrap();
        assert_eq!(
            details(&r).address,
            a.address_on(486, 1).unwrap().to_string()
        );
    }

    #[test]
    fn epoch_branches_refuse_the_receive_and_change_chains() {
        assert!(epoch_branch(0).is_err());
        assert!(epoch_branch(4_031).is_err());
        assert_eq!(epoch_branch(4_032).unwrap(), 2);
    }

    #[tokio::test]
    async fn state_survives_a_restart_and_refuses_another_xpub() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join(OnchainPayments::state_file_name(&account()));
        let open = |src: Arc<FakeSource>| {
            OnchainPayments::new(account(), Arc::new(TenSats), src, small())
                .with_persistence(&path)
                .unwrap()
        };
        let p = open(Arc::new(FakeSource::with_tip()));
        let r = p
            .create_incoming_payment_request(mint_opts(150))
            .await
            .unwrap();
        drop(p);

        let src = Arc::new(FakeSource::with_tip());
        let p = open(src.clone());
        // The reloaded open quote's address is watched again, as existing.
        assert_eq!(
            *src.watched.lock().unwrap(),
            vec![(ZPUB_ADDR0.to_string(), true)]
        );
        // The next quote takes a new address, not the open one's.
        let r2 = p
            .create_incoming_payment_request(mint_opts(150))
            .await
            .unwrap();
        assert_eq!(details(&r2).address, ZPUB_ADDR1);
        src.set(ZPUB_ADDR0, 1_500, 0);
        assert_eq!(p.poll_once().await.unwrap().len(), 1);
        drop(p);

        let p = open(Arc::new(FakeSource::with_tip()));
        assert_eq!(
            p.check_incoming_payment_status(&r.request_lookup_id)
                .await
                .unwrap()
                .len(),
            1
        );
        drop(p);

        let other = XpubAccount::parse(&xpub86(), Some(AddressKind::P2tr), None).unwrap();
        assert!(OnchainPayments::new(
            other,
            Arc::new(TenSats),
            Arc::new(FakeSource::with_tip()),
            small()
        )
        .with_persistence(&path)
        .is_err());
    }

    #[tokio::test]
    async fn outgoing_is_refused_and_settings_name_the_rail() {
        let (p, _) = backend(small());
        let opts = OutgoingPaymentOptions::Custom(Box::new(
            cdk::cdk_payment::CustomOutgoingPaymentOptions {
                method: METHOD.into(),
                request: "bc1q".into(),
                amount: None,
                max_fee_amount: None,
                timeout_secs: None,
                melt_options: None,
                extra_json: None,
                quote_id: cdk::mint::QuoteId::new(),
            },
        ));
        assert!(p
            .get_payment_quote(&tih_unit(), opts.clone())
            .await
            .is_err());
        assert!(p.make_payment(&tih_unit(), opts).await.is_err());
        let id = PaymentIdentifier::CustomId("x".into());
        assert!(p.check_outgoing_payment(&id).await.is_err());
        let s = p.get_settings().await.unwrap();
        assert_eq!(s.unit, "TiH");
        let v: serde_json::Value = serde_json::from_str(&s.custom[METHOD]).unwrap();
        assert_eq!(v["network"], "bitcoin");
        assert_eq!(v["confirmations"], 1);
    }

    #[test]
    fn msat_pricer_bills_whole_sats() {
        #[derive(Debug)]
        struct Msat;
        impl TihPricer for Msat {
            fn price(&self, tih: u64) -> Result<u64, PricingError> {
                Ok(tih * 1_500)
            }
        }
        let p = MsatToSats(Arc::new(Msat));
        assert_eq!(p.price(1).unwrap(), 2);
        assert_eq!(p.price(2).unwrap(), 3);
    }

    #[tokio::test]
    async fn wait_payment_event_streams_settlements() {
        let src = Arc::new(FakeSource::with_tip());
        let p = OnchainPayments::new(
            account(),
            Arc::new(TenSats),
            src.clone(),
            OnchainConfig {
                poll_interval: Duration::from_millis(5),
                ..small()
            },
        );
        let r = p
            .create_incoming_payment_request(mint_opts(100))
            .await
            .unwrap();
        src.set(&details(&r).address, 1_000, 0);
        let mut events = p.wait_payment_event().await.unwrap();
        let Event::PaymentReceived(got) =
            tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected a received payment")
        };
        assert_eq!(got.payment_identifier, r.request_lookup_id);
        p.cancel_payment_event_stream();
    }

    #[tokio::test]
    async fn cdk_mint_quote_is_paid_by_a_confirmed_payment() {
        use cdk::mint::{MintBuilder, MintMeltLimits, UnitConfig};
        use cdk::nuts::PaymentMethod;

        let localstore = Arc::new(cdk_sqlite::mint::memory::empty().await.unwrap());
        let mut builder = MintBuilder::new(localstore.clone());
        builder
            .configure_unit(
                tih_unit(),
                UnitConfig {
                    amounts: (0..12).map(|i| 1u64 << i).collect(),
                    input_fee_ppk: 0,
                },
            )
            .unwrap();
        let (p, src) = backend(small());
        builder
            .add_payment_processor(
                tih_unit(),
                PaymentMethod::Custom(METHOD.to_string()),
                MintMeltLimits::new(1, 1 << 20),
                Arc::new(p.clone()),
            )
            .await
            .unwrap();
        let mint = builder
            .build_with_seed(localstore, &[7u8; 64])
            .await
            .unwrap();
        let quote = mint
            .get_mint_quote(cdk::mint::MintQuoteRequest::Custom {
                method: cdk::nuts::PaymentMethod::Custom(METHOD.to_string()),
                request: cdk::nuts::MintQuoteCustomRequest {
                    amount: Some(cdk::Amount::from(150)),
                    unit: tih_unit(),
                    description: None,
                    pubkey: None,
                    extra: serde_json::Value::Null,
                },
            })
            .await
            .unwrap();
        let cdk::mint::MintQuoteResponse::Custom { response, .. } = quote else {
            panic!("expected a custom quote");
        };
        assert_eq!(response.amount_paid, cdk::Amount::ZERO);
        assert!(response
            .request
            .starts_with(&format!("bitcoin:{ZPUB_ADDR0}?amount=")));
        let quote2 = mint
            .get_mint_quote(cdk::mint::MintQuoteRequest::Custom {
                method: cdk::nuts::PaymentMethod::Custom(METHOD.to_string()),
                request: cdk::nuts::MintQuoteCustomRequest {
                    amount: Some(cdk::Amount::from(100)),
                    unit: tih_unit(),
                    description: None,
                    pubkey: None,
                    extra: serde_json::Value::Null,
                },
            })
            .await
            .unwrap();
        let cdk::mint::MintQuoteResponse::Custom {
            response: response2,
            ..
        } = quote2
        else {
            panic!("expected a custom quote");
        };
        // One transaction pays both orders (a batch send): both settle,
        // with distinct payment ids so cdk records each.
        *src.txid.lock().unwrap() = Some("batch".into());
        src.set(ZPUB_ADDR0, 1_500, 0);
        src.set(ZPUB_ADDR1, 1_000, 0);
        assert_eq!(p.poll_once().await.unwrap().len(), 2);
        for q in [&response.quote, &response2.quote] {
            let checked = mint.check_mint_quote(q).await.unwrap();
            let cdk::mint::MintQuoteResponse::Custom { response, .. } = checked else {
                panic!("expected a custom quote");
            };
            assert!(response.amount_paid > cdk::Amount::ZERO);
        }
    }

    /// The Esplora source sums what an address received from its
    /// transactions at the tip, and reports a bad tip or list.
    #[tokio::test]
    async fn esplora_reads_an_addresss_transactions() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let addr = "bc1qexample";
        Mock::given(method("GET"))
            .and(path("/blocks/tip/height"))
            .respond_with(ResponseTemplate::new(200).set_body_string("100"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/address/{addr}/txs")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                { "txid": "aa", "status": { "confirmed": true, "block_height": 95 },
                  "vout": [ { "scriptpubkey_address": addr, "value": 1000 },
                            { "scriptpubkey_address": "other", "value": 7 } ] },
                { "txid": "bb", "status": { "confirmed": false },
                  "vout": [ { "scriptpubkey_address": addr, "value": 500 } ] },
            ])))
            .mount(&server)
            .await;
        let src = EsploraSource::new(server.uri());
        assert_eq!(src.tip_height().await.unwrap(), 100);
        let (r, first) = src.received(addr, 1, 0).await.unwrap();
        assert_eq!((r.confirmed, r.pending), (1000, 500));
        assert_eq!(first.as_deref(), Some("aa"));
        // An answer that isn't a transaction list.
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/blocks/tip/height"))
            .respond_with(ResponseTemplate::new(200).set_body_string("100"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/address/{addr}/txs")))
            .respond_with(ResponseTemplate::new(200).set_body_string("[{"))
            .mount(&server)
            .await;
        assert!(src.received(addr, 1, 0).await.is_err());
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/blocks/tip/height"))
            .respond_with(ResponseTemplate::new(200).set_body_string("tall"))
            .mount(&server)
            .await;
        assert!(src.tip_height().await.is_err());
        assert!(src.received(addr, 1, 0).await.is_err());
    }
}
