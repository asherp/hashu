//! Client for a Hashpool mint (vnprc/hashpool), the first "designated
//! pool" expired epoch vouchers are mined into (#228).
//!
//! Hashpool credits shares to a key, not an account: the stratum username
//! is `<pubkey>.<worker>`. Its mint keeps a quote per accepted share,
//! locked (NUT-20) to that key, in one unit per daily epoch
//! (`hash_<pool key>_<epoch id>`). The mine finds its quotes with a signed
//! lookup (`POST /v1/mint/quote/pubkey`), mints them with NUT-04 method
//! `ehash`, and keeps the proofs: it never swaps them for sats.
//!
//! - **Key.** Derived from the mine's seed the way Hashpool's wallet
//!   derives one from its seed: the HMAC-SHA512 of the tag
//!   `hashpool/locking-key/v1\n` and the mint URL, keyed with the seed, as
//!   a BIP-32 master, child `m/0`. It never changes, so the
//!   pool's entry fee for a new key (its first five minutes earn nothing)
//!   is paid once.
//! - **Work per ehash.** Read from the mint's `GET /v1/ehash/epochs`, never
//!   assumed: in a weighted epoch (`share_scale` = s) one ehash is the work
//!   of one share at difficulty 2^s, which is 2^(s−8) TiH. A flat epoch
//!   (`share_scale` null) has no fixed work per ehash.

use std::collections::BTreeMap;

use bitcoin::bip32::{ChildNumber, Xpriv};
use cdk::amount::{FeeAndAmounts, SplitTarget};
use cdk::nuts::{
    BlindSignature, BlindedMessage, KeySet, MintRequest, PreMintSecrets, Proofs, SecretKey,
    SwapRequest,
};
use cdk::secret::Secret;
use cdk::Amount;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha512;

/// NUT-04 method a Hashpool mint issues shares with.
pub const MINT_METHOD: &str = "ehash";

/// Every Hashpool epoch unit starts with this.
pub const UNIT_PREFIX: &str = "hash_";

/// Worker suffix after the key in the stratum username, when none is set.
pub const DEFAULT_WORKER: &str = "hashu";

const KEY_TAG: &str = "hashpool/locking-key/v1\n";
const LOOKUP_TAG: &str = "Cashu_MintQuoteLookup_v1";

/// Quotes asked for per lookup page, and most pages read per lookup.
const PAGE: usize = 100;
const MAX_PAGES: usize = 20;

/// True for a Hashpool epoch unit.
pub fn is_share_unit(unit: &str) -> bool {
    unit.to_ascii_lowercase().starts_with(UNIT_PREFIX)
}

/// A mint URL as the key derivation hashes it: scheme and host lowercased
/// without a trailing dot, unreserved %-escapes in the path decoded, no
/// trailing slash. Matches Hashpool's wallet (and hashu.me).
pub fn normalize_mint_url(url: &str) -> Result<String, String> {
    let u = url::Url::parse(url.trim()).map_err(|e| format!("bad mint URL {url:?}: {e}"))?;
    let host = u.host_str().ok_or("mint URL has no host")?;
    let host = host.strip_suffix('.').unwrap_or(host);
    let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
    let mut path = String::new();
    let raw = u.path();
    let mut i = 0;
    let b = raw.as_bytes();
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = &raw[i + 1..i + 3];
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                let c = v as char;
                if c.is_ascii_alphanumeric() || "-._~".contains(c) {
                    path.push(c);
                } else {
                    path.push('%');
                    path.push_str(&hex.to_ascii_uppercase());
                }
                i += 3;
                continue;
            }
        }
        path.push(b[i] as char);
        i += 1;
    }
    let out = format!("{}://{host}{port}{path}", u.scheme());
    Ok(out.trim_end_matches('/').to_string())
}

/// The mine's mining key at Hashpool mint `mint_url`: child `m/<index>` of
/// the per-mint root derived from `seed`.
pub fn derive_key(seed: &[u8], mint_url: &str, index: u32) -> Result<SecretKey, String> {
    let mut mac = Hmac::<Sha512>::new_from_slice(seed).map_err(|e| e.to_string())?;
    mac.update(KEY_TAG.as_bytes());
    mac.update(normalize_mint_url(mint_url)?.as_bytes());
    let root = mac.finalize().into_bytes();
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let master = Xpriv::new_master(bitcoin::Network::Bitcoin, &root).map_err(|e| e.to_string())?;
    let child = ChildNumber::from_normal_idx(index).map_err(|e| e.to_string())?;
    let key = master
        .derive_priv(&secp, &[child])
        .map_err(|e| e.to_string())?
        .private_key;
    Ok(SecretKey::from(key))
}

/// The key's public half as Hashpool names it: `02` + x-only key, hex.
pub fn pubkey_hex(key: &SecretKey) -> String {
    let xonly = key.public_key().x_only_public_key();
    format!("02{xonly}")
}

/// What goes in the stratum username: `<pubkey>.<worker>`, the worker
/// cut to `[A-Za-z0-9_-]`.
pub fn stratum_user(key: &SecretKey, worker: &str) -> String {
    let w: String = worker
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let w = if w.is_empty() { DEFAULT_WORKER } else { &w };
    format!("{}.{w}", pubkey_hex(key))
}

/// Signature proving a quote lookup comes from the key's owner.
pub fn lookup_signature(key: &SecretKey, mint_pubkey: &str) -> Result<String, String> {
    let msg = format!("{LOOKUP_TAG}{mint_pubkey}{}", pubkey_hex(key));
    key.sign(msg.as_bytes())
        .map(|s| s.to_string())
        .map_err(|e| e.to_string())
}

/// TiH of work in one ehash of an epoch with share scale `scale`: 2^(s−8).
/// `None` for a flat epoch (no scale) or a scale below one TiH per ehash.
pub fn tih_per_ehash(scale: Option<u32>) -> Option<u64> {
    let s = scale?;
    (8..72).contains(&s).then(|| 1u64 << (s - 8))
}

/// One epoch as `GET /v1/ehash/epochs` lists it (the fields used here).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Epoch {
    pub unit: String,
    #[serde(default)]
    pub number: Option<u64>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub share_scale: Option<u32>,
    #[serde(default)]
    pub issued_total: Option<u64>,
    #[serde(default)]
    pub pot_sats: Option<u64>,
    #[serde(default)]
    pub spent_total: Option<u64>,
    #[serde(default)]
    pub paid_msat: Option<u64>,
    #[serde(default)]
    pub settled_at: Option<u64>,
}

impl Epoch {
    /// Where the day stands: `mining` (still open), `waiting` (closed, not
    /// paid out yet) or `paid` (its pot is known: ehash swaps for msat).
    pub fn stage(&self) -> &'static str {
        if self.pot_sats.is_some() && self.paid_msat.is_some() {
            "paid"
        } else if self.settled_at.is_none() {
            "mining"
        } else {
            "waiting"
        }
    }
}

/// msat a paid day pays for `amount` more of its ehash: its pot shared pro
/// rata, minus what earlier swaps took (Hashpool's formula; the pool
/// refuses any other output total). 0 when nothing is due.
pub fn payout_msat(epoch: &Epoch, amount: u64) -> u64 {
    let issued = u128::from(epoch.issued_total.unwrap_or(0));
    if issued == 0 {
        return 0;
    }
    let spent = u128::from(epoch.spent_total.unwrap_or(0));
    let pot = u128::from(epoch.pot_sats.unwrap_or(0));
    let paid = u128::from(epoch.paid_msat.unwrap_or(0));
    let due = ((spent + u128::from(amount)) * pot * 1000 / issued).saturating_sub(paid);
    u64::try_from(due).unwrap_or(u64::MAX)
}

/// The counters a swap that lost a race reports (code 11020): "...
/// spent_total N, paid_sats M ..." in its detail.
pub fn moved_counters(detail: &str) -> Option<(u64, u64)> {
    let after = |key: &str| -> Option<u64> {
        let i = detail.find(key)? + key.len();
        let digits: String = detail[i..]
            .trim_start()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    };
    Some((after("spent_total")?, after("paid_sats")?))
}

/// A share quote the lookup lists.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ShareQuote {
    pub quote: String,
    pub unit: String,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub amount: Option<u64>,
    #[serde(default)]
    pub amount_paid: Option<u64>,
    #[serde(default)]
    pub amount_issued: Option<u64>,
}

impl ShareQuote {
    /// Shares the quote still has to mint.
    pub fn mintable(&self) -> u64 {
        match &self.state {
            Some(s) => {
                if s == "PAID" {
                    self.amount.unwrap_or(0)
                } else {
                    0
                }
            }
            None => self
                .amount_paid
                .unwrap_or(0)
                .saturating_sub(self.amount_issued.unwrap_or(0)),
        }
    }

    fn is_share(&self) -> bool {
        is_share_unit(&self.unit) && self.method.as_deref().is_none_or(|m| m == MINT_METHOD)
    }
}

/// A Hashpool mint over HTTP.
#[derive(Debug, Clone)]
pub struct Client {
    base: String,
    http: reqwest::Client,
}

impl Client {
    pub fn new(mint_url: &str) -> Self {
        Self {
            base: mint_url.trim().trim_end_matches('/').to_string(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("reqwest client"),
        }
    }

    pub fn mint_url(&self) -> &str {
        &self.base
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        let res = self
            .http
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .map_err(|e| format!("GET {path}: {e}"))?;
        read(res, path).await
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, String> {
        let res = self
            .http
            .post(format!("{}{path}", self.base))
            .json(body)
            .send()
            .await
            .map_err(|e| format!("POST {path}: {e}"))?;
        read(res, path).await
    }

    /// The mint's public key (`/v1/info` `pubkey`), which lookups sign.
    pub async fn pubkey(&self) -> Result<String, String> {
        let info = self.get("/v1/info").await?;
        info["pubkey"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "mint info has no pubkey".into())
    }

    /// Every epoch the mint lists.
    pub async fn epochs(&self) -> Result<Vec<Epoch>, String> {
        let v = self.get("/v1/ehash/epochs").await?;
        serde_json::from_value(v["epochs"].clone()).map_err(|e| format!("ehash epochs: {e}"))
    }

    /// The key's share quotes that still have shares to mint, oldest first.
    pub async fn mintable_quotes(
        &self,
        key: &SecretKey,
        mint_pubkey: &str,
    ) -> Result<Vec<ShareQuote>, String> {
        let signature = lookup_signature(key, mint_pubkey)?;
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut after: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut body = json!({
                "pubkeys": [pubkey_hex(key)],
                "pubkey_signatures": [signature],
                "lookup_version": 2,
                "limit": PAGE,
                "only_mintable": true,
                "method": MINT_METHOD,
            });
            if let Some(a) = &after {
                body["after"] = json!(a);
            }
            let v = self.post("/v1/mint/quote/pubkey", &body).await?;
            let quotes = v["quotes"].as_array().ok_or("mint lookup: no quotes")?;
            // A mint that ignores the cursor would repeat the first page.
            if quotes
                .first()
                .and_then(|q| q["quote"].as_str())
                .is_some_and(|q| seen.contains(q))
            {
                break;
            }
            for q in quotes {
                if let Some(id) = q["quote"].as_str() {
                    seen.insert(id.to_string());
                }
                if let Ok(q) = serde_json::from_value::<ShareQuote>(q.clone()) {
                    if q.is_share() && q.mintable() > 0 {
                        out.push(q);
                    }
                }
            }
            let limit = v["page_limit"]
                .as_u64()
                .filter(|l| *l > 0)
                .unwrap_or(PAGE as u64);
            if (quotes.len() as u64) < limit {
                break;
            }
            after = quotes
                .last()
                .and_then(|q| q["quote"].as_str())
                .map(str::to_string);
            if after.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// The unit of every keyset the mint lists, by keyset id.
    pub async fn keyset_units(&self) -> Result<BTreeMap<String, String>, String> {
        let v = self.get("/v1/keysets").await?;
        Ok(v["keysets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|k| {
                Some((
                    k["id"].as_str()?.to_string(),
                    k["unit"].as_str()?.to_string(),
                ))
            })
            .collect())
    }

    /// Whether every one of `proofs` is unspent at the mint (NUT-07):
    /// neither spent nor held by a pending operation.
    pub async fn all_unspent(&self, proofs: &Proofs) -> Result<bool, String> {
        let ys = proofs
            .iter()
            .map(|p| p.y().map(|y| y.to_hex()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let v = self.post("/v1/checkstate", &json!({ "Ys": ys })).await?;
        let states = v["states"].as_array().cloned().unwrap_or_default();
        if states.len() != ys.len() {
            return Err(format!(
                "checkstate: {} states for {} proofs",
                states.len(),
                ys.len()
            ));
        }
        Ok(states
            .iter()
            .all(|s| s["state"].as_str() == Some("UNSPENT")))
    }

    /// The active keyset of `unit`, with its keys.
    pub async fn keyset(&self, unit: &str) -> Result<KeySet, String> {
        let v = self.get("/v1/keysets").await?;
        let id = v["keysets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|k| k["unit"].as_str() == Some(unit))
            .max_by_key(|k| k["active"].as_bool() == Some(true))
            .and_then(|k| k["id"].as_str())
            .ok_or_else(|| format!("no keyset for unit {unit}"))?
            .to_string();
        let v = self.get(&format!("/v1/keys/{id}")).await?;
        let ks: Vec<KeySet> = serde_json::from_value(v["keysets"].clone())
            .map_err(|e| format!("keys of {id}: {e}"))?;
        ks.into_iter()
            .find(|k| k.id.to_string() == id)
            .ok_or_else(|| format!("mint sent no keys for {id}"))
    }

    /// Mint `quote`'s `amount` shares, signed for `key` (NUT-20).
    pub async fn mint(
        &self,
        quote: &ShareQuote,
        amount: u64,
        key: &SecretKey,
    ) -> Result<Proofs, String> {
        let keyset = self.keyset(&quote.unit).await?;
        let pre = outputs(&keyset, &SplitTarget::None, amount)?;
        let mut req = MintRequest {
            quote: quote.quote.clone(),
            outputs: pre.blinded_messages(),
            signature: None,
        };
        req.sign(key).map_err(|e| e.to_string())?;
        let path = format!("/v1/mint/{MINT_METHOD}");
        let v = match self.post(&path, &json!(req)).await {
            Ok(v) => v,
            // A mint on the older NUT-20 message: sign that way and retry.
            Err(e) if e.contains("signature") => {
                req.sign_legacy(key.clone()).map_err(|e| e.to_string())?;
                self.post(&path, &json!(req)).await?
            }
            Err(e) => return Err(e),
        };
        unblind(&v, pre, &keyset)
    }

    /// Swap `inputs` (one unit) for fresh proofs: one set adding up to each
    /// of `amounts`, in order. Hands back the sets.
    pub async fn split(&self, inputs: Proofs, amounts: &[u64]) -> Result<Vec<Proofs>, String> {
        let plan = self.plan_split(inputs, amounts).await?;
        self.finish_split(&plan).await
    }

    /// Everything a split needs, made before anything is sent: keep it, and
    /// [`Self::finish_split`] can finish the split later, even if the
    /// first try's answer was lost.
    pub async fn plan_split(&self, inputs: Proofs, amounts: &[u64]) -> Result<SplitPlan, String> {
        let first = inputs.first().ok_or("nothing to swap")?;
        let keyset_id = first.keyset_id;
        let total_in = total(&inputs);
        let want: u64 = amounts.iter().sum();
        if total_in != want {
            return Err(format!("inputs hold {total_in}; asked for {want}"));
        }
        let v = self.get(&format!("/v1/keys/{keyset_id}")).await?;
        let ks: Vec<KeySet> = serde_json::from_value(v["keysets"].clone())
            .map_err(|e| format!("keys of {keyset_id}: {e}"))?;
        let keyset = ks
            .into_iter()
            .find(|k| k.id == keyset_id)
            .ok_or_else(|| format!("mint sent no keys for {keyset_id}"))?;
        let parts = amounts
            .iter()
            .map(|a| {
                if *a == 0 {
                    return Ok(Vec::new());
                }
                let pre = outputs(&keyset, &SplitTarget::None, *a)?;
                Ok(pre
                    .secrets
                    .into_iter()
                    .map(|p| SavedOutput {
                        blinded: p.blinded_message,
                        secret: p.secret,
                        r: p.r,
                    })
                    .collect())
            })
            .collect::<Result<_, String>>()?;
        Ok(SplitPlan {
            inputs,
            keyset,
            parts,
        })
    }

    /// Send a planned split, or, if the pool already took it (its answer
    /// was lost), get its signatures back with a restore (NUT-09).
    pub async fn finish_split(&self, plan: &SplitPlan) -> Result<Vec<Proofs>, String> {
        let all: Vec<BlindedMessage> = plan
            .parts
            .iter()
            .flatten()
            .map(|o| o.blinded.clone())
            .collect();
        let req = SwapRequest::new(plan.inputs.clone(), all.clone());
        let sigs: Vec<BlindSignature> = match self.post("/v1/swap", &json!(req)).await {
            Ok(v) => {
                serde_json::from_value(v["signatures"].clone()).map_err(|e| format!("swap: {e}"))?
            }
            Err(swap_err) => {
                let v = self
                    .post("/v1/restore", &json!({ "outputs": all }))
                    .await
                    .map_err(|_| swap_err.clone())?;
                let outs: Vec<BlindedMessage> =
                    serde_json::from_value(v["outputs"].clone()).unwrap_or_default();
                let sigs: Vec<BlindSignature> =
                    serde_json::from_value(v["signatures"].clone()).unwrap_or_default();
                // In the plan's order, every one of them.
                let by_b: BTreeMap<String, BlindSignature> = outs
                    .iter()
                    .zip(sigs)
                    .map(|(o, s)| (o.blinded_secret.to_hex(), s))
                    .collect();
                all.iter()
                    .map(|o| by_b.get(&o.blinded_secret.to_hex()).cloned())
                    .collect::<Option<Vec<_>>>()
                    .ok_or(swap_err)?
            }
        };
        if sigs.len() != all.len() {
            return Err(format!(
                "swap: {} signatures for {} outputs",
                sigs.len(),
                all.len()
            ));
        }
        let mut sigs = sigs.into_iter();
        plan.parts
            .iter()
            .map(|part| {
                let s: Vec<_> = sigs.by_ref().take(part.len()).collect();
                cdk::dhke::construct_proofs(
                    s,
                    part.iter().map(|o| o.r.clone()).collect(),
                    part.iter().map(|o| o.secret.clone()).collect(),
                    &plan.keyset.keys,
                )
                .map_err(|e| e.to_string())
            })
            .collect()
    }
}

/// Tag in front of every hash that makes a sweep output (see
/// [`sweep_output`]).
pub const SWEEP_TAG: &str = "hashu/ehash-sweep/v1/";

fn sweep_digest(seed: &[u8; 32], what: &str, counter: u32) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(SWEEP_TAG.as_bytes());
    h.update(what.as_bytes());
    h.update(seed);
    h.update(counter.to_be_bytes());
    h.finalize().into()
}

/// Secret of sweep output `counter`: NUT-11, locked to `pubkey` (hex), its
/// nonce the SHA-256 of [`SWEEP_TAG`] `nonce`, `seed` and the counter
/// (big-endian u32), in hex. Written out by hand, byte for byte, so the
/// wallet that holds `seed` builds the same string.
pub fn sweep_secret(seed: &[u8; 32], pubkey: &str, counter: u32) -> Secret {
    let nonce = hex::encode(sweep_digest(seed, "nonce", counter));
    Secret::new(format!(
        r#"["P2PK",{{"nonce":"{nonce}","data":"{pubkey}"}}]"#
    ))
}

/// Output `counter` of a sweep to the holder of `seed` (a wallet's
/// per-redemption secret): its secret ([`sweep_secret`]) and its blinding
/// factor (SHA-256 of [`SWEEP_TAG`] `r`, `seed`, counter) both follow from
/// `seed`, so the wallet can rebuild the output and fetch its signature
/// from the pool (NUT-09 restore) without asking the mine.
pub fn sweep_output(
    seed: &[u8; 32],
    pubkey: &str,
    counter: u32,
    amount: u64,
    keyset_id: cdk::nuts::Id,
) -> Result<SavedOutput, String> {
    let secret = sweep_secret(seed, pubkey, counter);
    let r = SecretKey::from_slice(&sweep_digest(seed, "r", counter)).map_err(|e| e.to_string())?;
    let (b, r) = cdk::dhke::blind_message(secret.as_bytes(), Some(r)).map_err(|e| e.to_string())?;
    Ok(SavedOutput {
        blinded: BlindedMessage::new(Amount::from(amount), keyset_id, b),
        secret,
        r,
    })
}

/// A swap of `inputs` into two parts on `keyset`: `to_holder` locked to
/// `pubkey` in sweep outputs `first..` ([`sweep_output`]), the rest back to
/// the mine less the keyset's input fee. Hands back the plan and the next
/// counter.
pub fn plan_sweep(
    inputs: Proofs,
    keyset: &KeySet,
    to_holder: u64,
    seed: &[u8; 32],
    pubkey: &str,
    first: u32,
) -> Result<(SplitPlan, u32), String> {
    let total_in = total(&inputs);
    let fee = (keyset.input_fee_ppk * inputs.len() as u64).div_ceil(1000);
    if to_holder == 0 || to_holder + fee > total_in {
        return Err(format!(
            "inputs hold {total_in}; asked for {to_holder} plus a fee of {fee}"
        ));
    }
    let amounts: Vec<u64> = keyset.keys.iter().map(|(a, _)| u64::from(*a)).collect();
    let fa = FeeAndAmounts::from((keyset.input_fee_ppk, amounts));
    let mut counter = first;
    let mut locked = Vec::new();
    for a in Amount::from(to_holder)
        .split(&fa)
        .map_err(|e| e.to_string())?
    {
        locked.push(sweep_output(
            seed,
            pubkey,
            counter,
            u64::from(a),
            keyset.id,
        )?);
        counter = counter.checked_add(1).ok_or("sweep counter ran out")?;
    }
    let change = total_in - to_holder - fee;
    let rest = if change == 0 {
        Vec::new()
    } else {
        outputs(keyset, &SplitTarget::None, change)?
            .secrets
            .into_iter()
            .map(|p| SavedOutput {
                blinded: p.blinded_message,
                secret: p.secret,
                r: p.r,
            })
            .collect()
    };
    Ok((
        SplitPlan {
            inputs,
            keyset: keyset.clone(),
            parts: vec![locked, rest],
        },
        counter,
    ))
}

/// One blank output of a planned split, with what unblinds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedOutput {
    pub blinded: BlindedMessage,
    pub secret: Secret,
    pub r: SecretKey,
}

/// A split of `inputs` into `parts` (see [`Client::plan_split`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitPlan {
    pub inputs: Proofs,
    pub keyset: KeySet,
    pub parts: Vec<Vec<SavedOutput>>,
}

/// A Cashu token of `proofs` at mint `mint_url`, in unit `unit` (`msat`
/// and the other standard units as such, any other as custom).
pub fn token(mint_url: &str, unit: &str, proofs: Proofs) -> Result<String, String> {
    let url: cdk::mint_url::MintUrl = mint_url.parse().map_err(|e| format!("mint URL: {e}"))?;
    let unit = match <cdk::nuts::CurrencyUnit as std::str::FromStr>::from_str(unit) {
        Ok(cdk::nuts::CurrencyUnit::Custom(_)) | Err(_) => {
            cdk::nuts::CurrencyUnit::Custom(unit.into())
        }
        Ok(standard) => standard,
    };
    Ok(cdk::nuts::Token::new(url, proofs, None, unit).to_string())
}

/// A swap of `inputs` for fresh outputs on `keyset` adding up to `amount`
/// (one part), to save before it is sent (see [`Client::finish_split`]).
pub fn plan_outputs(inputs: Proofs, keyset: &KeySet, amount: u64) -> Result<SplitPlan, String> {
    let pre = outputs(keyset, &SplitTarget::None, amount)?;
    Ok(SplitPlan {
        inputs,
        keyset: keyset.clone(),
        parts: vec![pre
            .secrets
            .into_iter()
            .map(|p| SavedOutput {
                blinded: p.blinded_message,
                secret: p.secret,
                r: p.r,
            })
            .collect()],
    })
}

/// Blank outputs adding up to `amount` on `keyset`.
fn outputs(keyset: &KeySet, target: &SplitTarget, amount: u64) -> Result<PreMintSecrets, String> {
    let amounts: Vec<u64> = keyset.keys.iter().map(|(a, _)| u64::from(*a)).collect();
    let fa = FeeAndAmounts::from((keyset.input_fee_ppk, amounts));
    PreMintSecrets::random(keyset.id, Amount::from(amount), target, &fa).map_err(|e| e.to_string())
}

fn unblind(v: &Value, pre: PreMintSecrets, keyset: &KeySet) -> Result<Proofs, String> {
    let sigs: Vec<BlindSignature> =
        serde_json::from_value(v["signatures"].clone()).map_err(|e| format!("mint: {e}"))?;
    cdk::dhke::construct_proofs(sigs, pre.rs(), pre.secrets(), &keyset.keys)
        .map_err(|e| e.to_string())
}

async fn read(res: reqwest::Response, path: &str) -> Result<Value, String> {
    let status = res.status();
    let v: Value = res.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let detail = v["detail"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {status}"));
        return Err(format!("{path}: {detail}"));
    }
    Ok(v)
}

/// Total of `proofs`.
pub fn total(proofs: &Proofs) -> u64 {
    proofs.iter().map(|p| u64::from(p.amount)).sum()
}

/// Group proofs by unit, as the pot stores them.
pub type ByUnit = BTreeMap<String, Proofs>;

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::bip32::DerivationPath;
    use cdk::nuts::nut02::KeySetVersion;
    use cdk::nuts::{BlindSignature, BlindedMessage, CurrencyUnit, MintKeySet, PublicKey};
    use std::str::FromStr;
    use std::sync::{Arc, Mutex};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    const UNIT: &str = "hash_02abc_1883908330235373";
    const MINT_PUB: &str = "02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn seed() -> Vec<u8> {
        vec![7u8; 64]
    }

    fn keyset_of(unit: &str) -> KeySet {
        let amounts: Vec<u64> = (0..16).map(|i| 1u64 << i).collect();
        let k = MintKeySet::generate_from_seed(
            &bitcoin::secp256k1::Secp256k1::new(),
            &[3u8; 32],
            &amounts,
            CurrencyUnit::Custom(unit.into()),
            DerivationPath::master(),
            0,
            None,
            KeySetVersion::Version00,
        );
        KeySet {
            id: k.id,
            unit: k.unit.clone(),
            active: Some(true),
            keys: k.keys.clone().into(),
            input_fee_ppk: 0,
            final_expiry: None,
        }
    }

    fn proofs_of(keyset: &KeySet, amounts: &[u64]) -> Proofs {
        amounts
            .iter()
            .map(|a| cdk::nuts::Proof {
                amount: Amount::from(*a),
                keyset_id: keyset.id,
                secret: Secret::generate(),
                c: cdk::nuts::SecretKey::generate().public_key(),
                witness: None,
                dleq: None,
                p2pk_e: None,
            })
            .collect()
    }

    #[test]
    fn sweep_outputs_follow_from_the_seed_alone() {
        let ks = keyset_of(UNIT);
        let a = sweep_output(&[1; 32], MINT_PUB, 4, 8, ks.id).unwrap();
        let b = sweep_output(&[1; 32], MINT_PUB, 4, 1, ks.id).unwrap();
        // Same counter, same seed: same secret and blinded point, whatever
        // amount the wallet puts on it to look it up.
        assert_eq!(a.secret, b.secret);
        assert_eq!(a.blinded.blinded_secret, b.blinded.blinded_secret);
        assert_ne!(
            a.blinded.blinded_secret,
            sweep_output(&[1; 32], MINT_PUB, 5, 8, ks.id)
                .unwrap()
                .blinded
                .blinded_secret
        );
        assert_ne!(
            a.secret,
            sweep_output(&[2; 32], MINT_PUB, 4, 8, ks.id)
                .unwrap()
                .secret
        );
        // NUT-11, locked to the holder's key, no tags.
        let s: cdk::nuts::nut10::Secret = a.secret.clone().try_into().unwrap();
        assert_eq!(s.kind(), cdk::nuts::Kind::P2PK);
        assert_eq!(s.secret_data().data(), MINT_PUB);
        assert!(a.secret.to_string().starts_with(r#"["P2PK",{"nonce":""#));
    }

    #[test]
    fn a_sweep_plan_locks_the_holders_part_and_returns_the_rest() {
        let ks = keyset_of(UNIT);
        let inputs = proofs_of(&ks, &[16, 8, 4]);
        let (plan, next) = plan_sweep(inputs, &ks, 11, &[1; 32], MINT_PUB, 7).unwrap();
        let sum = |p: &Vec<SavedOutput>| p.iter().map(|o| u64::from(o.blinded.amount)).sum::<u64>();
        assert_eq!(sum(&plan.parts[0]), 11);
        assert_eq!(sum(&plan.parts[1]), 17);
        assert_eq!(next, 7 + plan.parts[0].len() as u32);
        assert_eq!(
            plan.parts[0][0].blinded.blinded_secret,
            sweep_output(&[1; 32], MINT_PUB, 7, 1, ks.id)
                .unwrap()
                .blinded
                .blinded_secret
        );
        // All of it to the holder: no change outputs.
        let (all, _) = plan_sweep(proofs_of(&ks, &[4]), &ks, 4, &[1; 32], MINT_PUB, 0).unwrap();
        assert!(all.parts[1].is_empty());
        assert!(plan_sweep(proofs_of(&ks, &[4]), &ks, 5, &[1; 32], MINT_PUB, 0).is_err());
        assert!(plan_sweep(proofs_of(&ks, &[4]), &ks, 0, &[1; 32], MINT_PUB, 0).is_err());
        // A fee comes out of the mine's change.
        let mut fee = ks.clone();
        fee.input_fee_ppk = 1000;
        let (p, _) = plan_sweep(proofs_of(&fee, &[4, 4]), &fee, 4, &[1; 32], MINT_PUB, 0).unwrap();
        assert_eq!(sum(&p.parts[1]), 2);
        assert!(plan_sweep(proofs_of(&fee, &[4]), &fee, 4, &[1; 32], MINT_PUB, 0).is_err());
    }

    #[test]
    fn key_matches_the_hashpool_wallet_derivation() {
        // Reference from hashu.me's deriveMinerKey (noble/scure) for the
        // same 64 seed bytes and mint.
        let key = derive_key(&seed(), "https://mint.hashpool.dev/", 0).unwrap();
        assert_eq!(
            key.to_secret_hex(),
            "82ba8d6383286fe425862eb90112ed44c7682da232dddcf2166998cc8065b599"
        );
        assert_eq!(
            pubkey_hex(&key),
            "027044f822f25e3d1da0e7e192df44fd75a74955b3b3fe0d6860bdcd1fbb85bdd9"
        );
        // Another index is another key; the trailing slash doesn't matter.
        let k1 = derive_key(&seed(), "https://mint.hashpool.dev", 1).unwrap();
        assert_ne!(pubkey_hex(&k1), pubkey_hex(&key));
        assert!(derive_key(&seed(), "not a url", 0).is_err());
        assert!(derive_key(&seed(), "https://x", 1 << 31).is_err());
    }

    #[test]
    fn mint_urls_normalize() {
        let n = |u| normalize_mint_url(u).unwrap();
        assert_eq!(
            n("HTTPS://Mint.Hashpool.Dev./"),
            "https://mint.hashpool.dev"
        );
        assert_eq!(
            n("http://localhost:3338/a%7Eb%2F/"),
            "http://localhost:3338/a~b%2F"
        );
        assert_eq!(n("https://m.example/x%zz"), "https://m.example/x%zz");
        assert!(normalize_mint_url("mailto:me").is_err());
    }

    #[test]
    fn stratum_user_is_key_dot_worker() {
        let key = derive_key(&seed(), "https://mint.hashpool.dev", 0).unwrap();
        let pk = pubkey_hex(&key);
        assert_eq!(stratum_user(&key, "rig 1!"), format!("{pk}.rig1"));
        assert_eq!(stratum_user(&key, "!!"), format!("{pk}.{DEFAULT_WORKER}"));
    }

    #[test]
    fn paid_days_pay_their_pot_pro_rata() {
        let mut e: Epoch = serde_json::from_value(json!({"unit": "hash_x_1"})).unwrap();
        assert_eq!(e.stage(), "mining");
        assert_eq!(payout_msat(&e, 10), 0);
        e.settled_at = Some(1);
        assert_eq!(e.stage(), "waiting");
        e.issued_total = Some(100);
        e.spent_total = Some(10);
        e.pot_sats = Some(1000);
        e.paid_msat = Some(100_000);
        assert_eq!(e.stage(), "paid");
        // (10 + 10) * 1000 * 1000 / 100 - 100000
        assert_eq!(payout_msat(&e, 10), 100_000);
        e.paid_msat = Some(10_000_000);
        assert_eq!(payout_msat(&e, 10), 0);
        assert_eq!(
            moved_counters("epoch moved: spent_total 12, paid_sats 3400 now"),
            Some((12, 3400))
        );
        assert_eq!(moved_counters("spent_total x"), None);
        assert_eq!(moved_counters("nothing"), None);
    }

    #[test]
    fn work_per_ehash_comes_from_the_scale() {
        assert_eq!(tih_per_ehash(Some(13)), Some(32));
        assert_eq!(tih_per_ehash(Some(8)), Some(1));
        assert_eq!(tih_per_ehash(Some(7)), None);
        assert_eq!(tih_per_ehash(None), None);
        assert!(is_share_unit("HASH_ab_1"));
        assert!(!is_share_unit("sat"));
    }

    #[test]
    fn lookup_signature_verifies() {
        let key = derive_key(&seed(), "https://mint.hashpool.dev", 0).unwrap();
        let sig = lookup_signature(&key, MINT_PUB).unwrap();
        let msg = format!("{LOOKUP_TAG}{MINT_PUB}{}", pubkey_hex(&key));
        let pk = PublicKey::from_hex(pubkey_hex(&key)).unwrap();
        pk.verify(
            msg.as_bytes(),
            &bitcoin::secp256k1::schnorr::Signature::from_str(&sig).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn quote_mintable_amounts() {
        let q = |state: Option<&str>, amount, paid, issued| ShareQuote {
            quote: "q".into(),
            unit: UNIT.into(),
            method: None,
            state: state.map(str::to_string),
            amount: Some(amount),
            amount_paid: Some(paid),
            amount_issued: Some(issued),
        };
        assert_eq!(q(Some("PAID"), 4, 0, 0).mintable(), 4);
        assert_eq!(q(Some("ISSUED"), 4, 0, 0).mintable(), 0);
        assert_eq!(q(None, 0, 5, 2).mintable(), 3);
        assert_eq!(q(None, 0, 1, 2).mintable(), 0);
    }

    /// A Hashpool mint stand-in that really signs: one keyset for [`UNIT`].
    struct Fake {
        keyset: MintKeySet,
        owner: PublicKey,
        /// Every mint request's signature checked out.
        mints: Arc<Mutex<u32>>,
    }

    impl Fake {
        fn new(owner: PublicKey) -> Self {
            let amounts: Vec<u64> = (0..16).map(|i| 1u64 << i).collect();
            let keyset = MintKeySet::generate_from_seed(
                &bitcoin::secp256k1::Secp256k1::new(),
                &[9u8; 32],
                &amounts,
                CurrencyUnit::Custom(UNIT.into()),
                DerivationPath::master(),
                0,
                None,
                KeySetVersion::Version00,
            );
            Self {
                keyset,
                owner,
                mints: Arc::new(Mutex::new(0)),
            }
        }

        fn public(&self) -> KeySet {
            KeySet {
                id: self.keyset.id,
                unit: self.keyset.unit.clone(),
                active: Some(true),
                keys: self.keyset.keys.clone().into(),
                input_fee_ppk: 0,
                final_expiry: None,
            }
        }

        fn sign(&self, outputs: &[BlindedMessage]) -> Vec<BlindSignature> {
            outputs
                .iter()
                .map(|o| {
                    let pair = &self.keyset.keys[&o.amount];
                    let c = cdk::dhke::sign_message(&pair.secret_key, &o.blinded_secret).unwrap();
                    BlindSignature::new(
                        o.amount,
                        c,
                        self.keyset.id,
                        &o.blinded_secret,
                        &pair.secret_key,
                    )
                    .unwrap()
                })
                .collect()
        }
    }

    struct MintResponder(Arc<Fake>);
    impl Respond for MintResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let r: MintRequest<String> = serde_json::from_slice(&req.body).unwrap();
            if r.verify_signature(self.0.owner).is_err() {
                return ResponseTemplate::new(400)
                    .set_body_json(json!({"detail": "bad signature", "code": 20008}));
            }
            *self.0.mints.lock().unwrap() += 1;
            ResponseTemplate::new(200).set_body_json(json!({"signatures": self.0.sign(&r.outputs)}))
        }
    }

    struct SwapResponder(Arc<Fake>);
    impl Respond for SwapResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let r: SwapRequest = serde_json::from_slice(&req.body).unwrap();
            let total_in: u64 = r.inputs().iter().map(|p| u64::from(p.amount)).sum();
            let total_out: u64 = r.outputs().iter().map(|o| u64::from(o.amount)).sum();
            for p in r.inputs() {
                let pair = &self.0.keyset.keys[&p.amount];
                cdk::dhke::verify_message(&pair.secret_key, p.c, p.secret.as_bytes()).unwrap();
            }
            if total_in != total_out {
                return ResponseTemplate::new(400).set_body_json(json!({"detail": "unbalanced"}));
            }
            ResponseTemplate::new(200)
                .set_body_json(json!({"signatures": self.0.sign(r.outputs())}))
        }
    }

    struct LookupResponder {
        owner: String,
        quotes: Vec<Value>,
    }
    impl Respond for LookupResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let b: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(b["pubkeys"][0], self.owner.as_str());
            let sig = bitcoin::secp256k1::schnorr::Signature::from_str(
                b["pubkey_signatures"][0].as_str().unwrap(),
            )
            .unwrap();
            let msg = format!("{LOOKUP_TAG}{MINT_PUB}{}", self.owner);
            if PublicKey::from_hex(&self.owner)
                .unwrap()
                .verify(msg.as_bytes(), &sig)
                .is_err()
            {
                return ResponseTemplate::new(400).set_body_json(json!({"detail": "bad sig"}));
            }
            // Two quotes a page: the second page starts after the cursor.
            let start = match b["after"].as_str() {
                None => 0,
                Some(a) => self.quotes.iter().position(|q| q["quote"] == a).unwrap() + 1,
            };
            let page: Vec<_> = self.quotes.iter().skip(start).take(2).cloned().collect();
            ResponseTemplate::new(200).set_body_json(json!({"quotes": page, "page_limit": 2}))
        }
    }

    async fn server(fake: Arc<Fake>, quotes: Vec<Value>) -> MockServer {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"pubkey": MINT_PUB})))
            .mount(&s)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/ehash/epochs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"epochs": [
                {"unit": "hash_02abc_1", "number": 1, "share_scale": null, "state": "final"},
                {"unit": UNIT, "number": 21, "share_scale": 13, "state": "open", "issued_total": null},
            ]})))
            .mount(&s)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/keysets"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"keysets": [
                {"id": "00ffffffffffffff", "unit": "sat", "active": true},
                {"id": fake.keyset.id.to_string(), "unit": UNIT, "active": true},
            ]})))
            .mount(&s)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/v1/keys/{}", fake.keyset.id)))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"keysets": [fake.public()]})),
            )
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/mint/ehash"))
            .respond_with(MintResponder(fake.clone()))
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/swap"))
            .respond_with(SwapResponder(fake.clone()))
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/mint/quote/pubkey"))
            .respond_with(LookupResponder {
                owner: fake.owner.to_hex(),
                quotes,
            })
            .mount(&s)
            .await;
        s
    }

    fn owner_key() -> (SecretKey, PublicKey) {
        let key = derive_key(&seed(), "https://mint.hashpool.dev", 0).unwrap();
        let pk = PublicKey::from_hex(pubkey_hex(&key)).unwrap();
        (key, pk)
    }

    #[tokio::test]
    async fn collects_mints_and_splits_shares() {
        let (key, pk) = owner_key();
        let fake = Arc::new(Fake::new(pk));
        let quotes = vec![
            json!({"quote": "q1", "unit": UNIT, "method": "ehash", "state": "PAID", "amount": 3}),
            json!({"quote": "q2", "unit": UNIT, "state": "ISSUED", "amount": 1}),
            json!({"quote": "q3", "unit": "sat", "state": "PAID", "amount": 9}),
            json!({"quote": "q4", "unit": UNIT, "amount_paid": 5, "amount_issued": 0}),
            json!({"quote": "q5", "unit": UNIT, "method": "bolt11", "state": "PAID", "amount": 2}),
        ];
        let s = server(fake.clone(), quotes).await;
        let c = Client::new(&format!("{}/", s.uri()));
        assert_eq!(c.mint_url(), s.uri());
        assert_eq!(c.pubkey().await.unwrap(), MINT_PUB);
        let epochs = c.epochs().await.unwrap();
        assert_eq!(epochs[1].share_scale, Some(13));
        assert_eq!(tih_per_ehash(epochs[0].share_scale), None);

        // Pages through all five and keeps the two mintable share quotes.
        let mintable = c.mintable_quotes(&key, MINT_PUB).await.unwrap();
        let ids: Vec<_> = mintable.iter().map(|q| q.quote.as_str()).collect();
        assert_eq!(ids, ["q1", "q4"]);

        let mut held = Proofs::new();
        for q in &mintable {
            held.extend(c.mint(q, q.mintable(), &key).await.unwrap());
        }
        assert_eq!(total(&held), 8);
        assert_eq!(*fake.mints.lock().unwrap(), 2);

        // Split 8 into a 3 for a claimant and 5 kept back.
        let parts = c.split(held, &[3, 0, 5]).await.unwrap();
        assert_eq!(parts.iter().map(total).collect::<Vec<_>>(), [3, 0, 5]);
        assert!(c.split(parts[0].clone(), &[4]).await.is_err());
        assert!(c.split(Proofs::new(), &[]).await.is_err());
    }

    #[tokio::test]
    async fn a_wrong_key_is_refused() {
        let (_, pk) = owner_key();
        let fake = Arc::new(Fake::new(pk));
        let s = server(fake.clone(), vec![]).await;
        let c = Client::new(&s.uri());
        let other = derive_key(&seed(), "https://mint.hashpool.dev", 5).unwrap();
        let q = ShareQuote {
            quote: "q1".into(),
            unit: UNIT.into(),
            method: None,
            state: Some("PAID".into()),
            amount: Some(1),
            amount_paid: None,
            amount_issued: None,
        };
        let e = c.mint(&q, 1, &other).await.unwrap_err();
        assert!(e.contains("bad signature"), "{e}");
        let e = c.mintable_quotes(&other, MINT_PUB).await;
        assert!(e.is_err());
        let mut nokey = q.clone();
        nokey.unit = "hash_none_1".into();
        assert!(c
            .mint(&nokey, 1, &other)
            .await
            .unwrap_err()
            .contains("no keyset"));
    }

    #[tokio::test]
    async fn an_unreachable_or_odd_mint_errors() {
        let c = Client::new("http://127.0.0.1:9");
        assert!(c.pubkey().await.is_err());
        assert!(c.epochs().await.is_err());
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&s)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&s)
            .await;
        let c = Client::new(&s.uri());
        assert_eq!(c.pubkey().await.unwrap_err(), "mint info has no pubkey");
        assert!(c.epochs().await.is_err());
        let (key, _) = owner_key();
        let e = c.mintable_quotes(&key, MINT_PUB).await.unwrap_err();
        assert!(e.contains("HTTP 500"), "{e}");
    }
}
#[cfg(test)]
mod sweep_vector {
    /// The wallet (hashu.me src/js/ehash-sweep.ts) checks the same vector:
    /// both must build each sweep output byte for byte alike.
    #[test]
    fn sweep_output_matches_the_wallets_vector() {
        let pk = "02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let id: cdk::nuts::Id = "009a1f293253e41e".parse().unwrap();
        let o = super::sweep_output(&[7u8; 32], pk, 3, 1, id).unwrap();
        assert_eq!(
            o.secret.to_string(),
            r#"["P2PK",{"nonce":"710714fade3058811671c66785af2db5a6bd1139706233770524894458aec271","data":"02aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]"#
        );
        assert_eq!(
            o.r.to_secret_hex(),
            "5c0d84c179a09a4135b7685227b6be2d83c4b65dfc51ef51fdcd33b0c8c1be6a"
        );
        assert_eq!(
            o.blinded.blinded_secret.to_hex(),
            "02c54ef8433150d94baaa250c91b05bcd1ce72d14228e8d288be716676b656834f"
        );
    }
}
