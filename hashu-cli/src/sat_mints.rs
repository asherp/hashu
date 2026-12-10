//! Sats from mints the operator trusts.
//!
//! The operator picks sat mints (in the operator app, saved with the other
//! operator settings) whose ecash the mine takes as payment. A redemption
//! payment request in `sat` lists exactly those mints. When a wallet pays
//! it, the mine melts the sats at once, at the mint they came from, into a
//! Lightning invoice from its own node: the same purchase as a Lightning
//! payment, then the redemption. The mine never keeps the payer's ecash and
//! never pays sats out; it is the one-way sat -> TiH swap, done by the mine
//! instead of the wallet.
//!
//! Each trusted mint gets a wallet here, in one database (`sat-inbox.sqlite`
//! in the data dir) under a seed derived from the mine's. A melt's unused
//! fee reserve comes back to that wallet as change and stays there: the
//! operator sees it per mint.
//!
//! **Batches.** A melt per payment costs a Lightning fee reserve each time
//! (4 sats at least at Hashpool), more than a small payment is worth. So
//! the operator can set a threshold (`sat_melt_at_sats`, no default): the
//! mine then swaps each payment at its mint into proofs of its own (no
//! Lightning, so no routing fee), keeps them here, mints the TiH at once,
//! and melts a mint's whole balance into an invoice from its own node once
//! it holds the threshold there ([`SatInbox::melt_to_node`]), or when the
//! operator says so. Held ecash is the mint's IOU until it is melted: if
//! that mint fails, the mine loses it. Still one-way: sats in, never out.

use std::collections::HashMap;
use std::sync::Arc;

use cdk::cdk_payment::DynMintPayment;
use cdk::nuts::{CurrencyUnit, PaymentMethod};
use cdk::wallet::Wallet;
use serde::Serialize;
use tokio::sync::Mutex;

/// The database type the wallets share.
type Db = Arc<dyn cdk::cdk_database::WalletDatabase<cdk::cdk_database::Error> + Send + Sync>;

/// The mine's wallets at the sat mints it trusts.
pub struct SatInbox {
    db: Db,
    seed: [u8; 64],
    wallets: Mutex<HashMap<String, Wallet>>,
    /// The mine's Lightning node, which invoices a batch melt.
    node: Option<DynMintPayment>,
    /// One batch melt at a time.
    melting: Mutex<()>,
    /// The last batch melt per mint (kept in memory).
    melts: std::sync::Mutex<HashMap<String, BatchMelt>>,
}

/// One batch melt of held sats into the mine's node, as it went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatchMelt {
    pub at_ms: u64,
    /// Sats the invoice was for (what reached the node).
    pub sats: u64,
    /// Lightning fee the mint charged.
    pub fee_sats: u64,
    /// Why it didn't melt, when it didn't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Tries a batch melt makes at sizing its invoice under the mint's fee
/// reserve.
pub const MELT_TRIES: usize = 5;

impl std::fmt::Debug for SatInbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SatInbox").finish_non_exhaustive()
    }
}

impl SatInbox {
    /// Wallets kept in `db`, under a seed derived from the mine's `seed`
    /// (so it is never the mine's own).
    pub fn new(db: Db, mine_seed: &[u8]) -> Self {
        use sha2::{Digest, Sha512};
        let mut h = Sha512::new();
        h.update(b"hashu-sat-inbox\n");
        h.update(mine_seed);
        let seed: [u8; 64] = h.finalize().into();
        Self {
            db,
            seed,
            wallets: Mutex::new(HashMap::new()),
            node: None,
            melting: Mutex::new(()),
            melts: Default::default(),
        }
    }

    /// Batch melts are paid into invoices from `node`, the mine's own.
    pub fn with_node(mut self, node: DynMintPayment) -> Self {
        self.node = Some(node);
        self
    }

    /// In `<data_dir>/sat-inbox.sqlite`.
    pub async fn open(data_dir: &std::path::Path, mine_seed: &[u8]) -> anyhow::Result<Self> {
        let path = data_dir.join("sat-inbox.sqlite");
        let db = cdk_sqlite::WalletSqliteDatabase::new(path.to_string_lossy().as_ref())
            .await
            .map_err(|e| anyhow::anyhow!("open {}: {e}", path.display()))?;
        Ok(Self::new(Arc::new(db), mine_seed))
    }

    /// In memory (tests).
    pub async fn in_memory(mine_seed: &[u8]) -> anyhow::Result<Self> {
        let db = cdk_sqlite::wallet::memory::empty().await?;
        Ok(Self::new(Arc::new(db), mine_seed))
    }

    /// The mine's `sat` wallet at `mint_url`.
    pub async fn wallet(&self, mint_url: &str) -> anyhow::Result<Wallet> {
        self.wallet_in(mint_url, CurrencyUnit::Sat).await
    }

    /// The mine's wallet in `unit` at `mint_url` (`msat` at an ehash pool
    /// holds what the mine's ehash converted to, see
    /// [`crate::ehash_swap`]).
    pub async fn wallet_in(&self, mint_url: &str, unit: CurrencyUnit) -> anyhow::Result<Wallet> {
        let key = format!("{unit} {mint_url}");
        let mut map = self.wallets.lock().await;
        if let Some(w) = map.get(&key) {
            return Ok(w.clone());
        }
        let w = Wallet::new(mint_url, unit, self.db.clone(), self.seed, None)?;
        map.insert(key, w.clone());
        Ok(w)
    }

    /// Keep `proofs` (already the mine's, in `unit` at `mint_url`) in its
    /// wallet there.
    pub async fn keep(
        &self,
        mint_url: &str,
        unit: CurrencyUnit,
        proofs: cdk::nuts::Proofs,
    ) -> anyhow::Result<()> {
        let w = self.wallet_in(mint_url, unit.clone()).await?;
        let url: cdk::mint_url::MintUrl = mint_url.parse()?;
        let infos = proofs
            .into_iter()
            .map(|p| {
                cdk::types::ProofInfo::new(p, url.clone(), cdk::nuts::State::Unspent, unit.clone())
            })
            .collect::<Result<Vec<_>, _>>()?;
        w.localstore.update_proofs(infos, vec![]).await?;
        Ok(())
    }

    /// What the mine holds in `unit` at `mint_url`.
    pub async fn balance_in(&self, mint_url: &str, unit: CurrencyUnit) -> anyhow::Result<u64> {
        Ok(u64::from(
            self.wallet_in(mint_url, unit)
                .await?
                .total_balance()
                .await?,
        ))
    }

    /// Pay `invoice` from what the mine holds in `unit` at `mint_url`.
    /// Returns the amount and the fee paid, in `unit`.
    pub async fn pay_from(
        &self,
        mint_url: &str,
        unit: CurrencyUnit,
        invoice: &str,
    ) -> anyhow::Result<(u64, u64)> {
        let w = self.wallet_in(mint_url, unit).await?;
        let quote = w
            .melt_quote(
                PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Bolt11),
                invoice.to_string(),
                None,
                None,
            )
            .await?;
        let have = u64::from(w.total_balance().await?);
        let need = u64::from(quote.amount) + u64::from(quote.fee_reserve);
        if have < need {
            anyhow::bail!(
                "this needs {need} ({} plus up to {} in fees); the mine holds {have} there",
                quote.amount,
                quote.fee_reserve
            );
        }
        let done = w
            .prepare_melt(&quote.id, HashMap::new())
            .await?
            .confirm()
            .await?;
        if done.state() != cdk::nuts::MeltQuoteState::Paid {
            anyhow::bail!("the payment is {} at the pool", done.state());
        }
        Ok((u64::from(done.amount()), u64::from(done.fee_paid())))
    }

    /// Sats left at `mint_url`: unused fee reserves of past melts.
    pub async fn balance(&self, mint_url: &str) -> anyhow::Result<u64> {
        Ok(u64::from(
            self.wallet(mint_url).await?.total_balance().await?,
        ))
    }

    /// The fee reserve `mint_url` asks to pay `invoice`, in sats.
    pub async fn fee_reserve(&self, mint_url: &str, invoice: &str) -> anyhow::Result<u64> {
        let w = self.wallet(mint_url).await?;
        let q = w
            .melt_quote(
                PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Bolt11),
                invoice.to_string(),
                None,
                None,
            )
            .await?;
        Ok(u64::from(q.fee_reserve))
    }

    /// Pay `invoice` with `proofs` from `mint_url`. Checks first that the
    /// proofs cover the invoice and the mint's fee reserve, so a refusal
    /// spends nothing. Change comes back to the mine's wallet there.
    pub async fn pay_invoice(
        &self,
        mint_url: &str,
        invoice: &str,
        proofs: cdk::nuts::Proofs,
    ) -> Result<(), PayError> {
        let w = self.wallet(mint_url).await.map_err(PayError::Mint)?;
        let quote = w
            .melt_quote(
                PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Bolt11),
                invoice.to_string(),
                None,
                None,
            )
            .await
            .map_err(|e| PayError::Mint(e.into()))?;
        let need = u64::from(quote.amount) + u64::from(quote.fee_reserve);
        let have: u64 = proofs.iter().map(|p| u64::from(p.amount)).sum();
        if have < need {
            return Err(PayError::Short { have, need });
        }
        // Spent or pending proofs would fail the melt itself: refuse first.
        if !self.all_unspent(&w, &proofs).await? {
            return Err(PayError::Refused(
                "some of them are already spent or in use".into(),
            ));
        }
        let prepared = w
            .prepare_melt_proofs(&quote.id, proofs.clone(), HashMap::new())
            .await
            .map_err(|e| PayError::Refused(e.to_string()))?;
        if let Err(e) = prepared.confirm().await {
            // Nothing spent if the mint still has every proof unspent.
            return Err(match self.all_unspent(&w, &proofs).await {
                Ok(true) => PayError::Refused(e.to_string()),
                _ => PayError::Failed(e.to_string()),
            });
        }
        Ok(())
    }

    /// Take `proofs` (a payer's sats at `mint_url`) as the mine's own:
    /// swap them there for fresh proofs held here. Checks first that they
    /// cover `need` and are unspent, so a refusal spends nothing. Returns
    /// the sats now held from them (after the mint's input fee).
    pub async fn take(
        &self,
        mint_url: &str,
        proofs: cdk::nuts::Proofs,
        need: u64,
    ) -> Result<u64, PayError> {
        let w = self.wallet(mint_url).await.map_err(PayError::Mint)?;
        let have: u64 = proofs.iter().map(|p| u64::from(p.amount)).sum();
        if have < need {
            return Err(PayError::Short { have, need });
        }
        if !self.all_unspent(&w, &proofs).await? {
            return Err(PayError::Refused(
                "some of them are already spent or in use".into(),
            ));
        }
        match w
            .receive_proofs(proofs.clone(), Default::default(), None, None)
            .await
        {
            Ok(got) => Ok(u64::from(got)),
            Err(e) => Err(match self.all_unspent(&w, &proofs).await {
                Ok(true) => PayError::Refused(e.to_string()),
                _ => PayError::Failed(e.to_string()),
            }),
        }
    }

    /// Sats held per mint (any mint the inbox has a sat wallet at, trusted
    /// now or not), by mint URL. Mints holding nothing are left out.
    pub async fn held(&self) -> anyhow::Result<std::collections::BTreeMap<String, u64>> {
        let proofs = self
            .db
            .get_proofs(
                None,
                Some(CurrencyUnit::Sat),
                Some(vec![cdk::nuts::State::Unspent]),
                None,
            )
            .await?;
        let mut out = std::collections::BTreeMap::new();
        for p in proofs {
            let url = p.mint_url.to_string();
            *out.entry(url).or_insert(0) += u64::from(p.proof.amount);
        }
        out.retain(|_, v| *v > 0);
        Ok(out)
    }

    /// The last batch melt at `mint_url`, if any since the mine started.
    pub fn last_melt(&self, mint_url: &str) -> Option<BatchMelt> {
        self.melts.lock().unwrap().get(&melt_key(mint_url)).cloned()
    }

    /// Melt every sat held at `mint_url` into an invoice from the mine's
    /// node: the invoice is sized so it plus the mint's fee reserve fits
    /// what is held. Unused reserve comes back as change and stays held.
    pub async fn melt_to_node(&self, mint_url: &str) -> Result<BatchMelt, String> {
        let r = self.try_melt_to_node(mint_url).await;
        let rec = match &r {
            Ok(m) => m.clone(),
            Err(e) => BatchMelt {
                at_ms: now_ms(),
                sats: 0,
                fee_sats: 0,
                error: Some(e.clone()),
            },
        };
        match &r {
            Ok(m) => tracing::info!(
                mint = mint_url,
                sats = m.sats,
                fee = m.fee_sats,
                "held sats melted to the mine's node"
            ),
            Err(e) => tracing::warn!(mint = mint_url, error = %e, "batch melt of held sats failed"),
        }
        self.melts.lock().unwrap().insert(melt_key(mint_url), rec);
        r
    }

    async fn try_melt_to_node(&self, mint_url: &str) -> Result<BatchMelt, String> {
        let _one = self.melting.lock().await;
        let node = self
            .node
            .as_ref()
            .ok_or("this mine has no Lightning node to melt into")?;
        let w = self.wallet(mint_url).await.map_err(|e| e.to_string())?;
        let held = u64::from(w.total_balance().await.map_err(|e| e.to_string())?);
        if held == 0 {
            return Err(format!("the mine holds no sats at {mint_url}"));
        }
        let mut amount = held;
        for _ in 0..MELT_TRIES {
            let invoice = node
                .create_incoming_payment_request(cdk::cdk_payment::IncomingPaymentOptions::Bolt11(
                    cdk::cdk_payment::Bolt11IncomingPaymentOptions {
                        description: Some("Hashu: held sats melted".into()),
                        amount: cdk::Amount::new(amount, CurrencyUnit::Sat),
                        unix_expiry: Some(now_ms() / 1000 + 600),
                    },
                ))
                .await
                .map_err(|e| format!("the mine's node made no invoice: {e}"))?
                .request;
            let quote = w
                .melt_quote(
                    PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Bolt11),
                    invoice,
                    None,
                    None,
                )
                .await
                .map_err(|e| format!("{mint_url} wouldn't quote the melt: {e}"))?;
            let need = u64::from(quote.amount) + u64::from(quote.fee_reserve);
            if need > held {
                // Shrink the invoice by what didn't fit, and quote again.
                match amount.checked_sub(need - held).filter(|a| *a > 0) {
                    Some(a) => {
                        amount = a;
                        continue;
                    }
                    None => break,
                }
            }
            let done = w
                .prepare_melt(&quote.id, HashMap::new())
                .await
                .map_err(|e| e.to_string())?
                .confirm()
                .await
                .map_err(|e| e.to_string())?;
            if done.state() != cdk::nuts::MeltQuoteState::Paid {
                return Err(format!("the melt is {} at {mint_url}", done.state()));
            }
            return Ok(BatchMelt {
                at_ms: now_ms(),
                sats: u64::from(done.amount()),
                fee_sats: u64::from(done.fee_paid()),
                error: None,
            });
        }
        Err(format!(
            "{held} sats held at {mint_url} don't cover a melt and its fee reserve yet"
        ))
    }

    /// Melt every mint's held sats that reached `threshold`. Returns how
    /// many mints melted.
    pub async fn melt_due(&self, threshold: u64) -> usize {
        let held = match self.held().await {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "couldn't read held sats");
                return 0;
            }
        };
        let mut n = 0;
        for (mint, sats) in held {
            if sats >= threshold && self.melt_to_node(&mint).await.is_ok() {
                n += 1;
            }
        }
        n
    }

    async fn all_unspent(&self, w: &Wallet, proofs: &cdk::nuts::Proofs) -> Result<bool, PayError> {
        let states = w
            .check_proofs_spent(proofs.clone())
            .await
            .map_err(|e| PayError::Mint(e.into()))?;
        Ok(states.iter().all(|s| s.state == cdk::nuts::State::Unspent))
    }
}

fn melt_key(mint_url: &str) -> String {
    crate::operator::normalize_mint_url(mint_url).unwrap_or_else(|_| mint_url.to_string())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Why [`SatInbox::pay_invoice`] or [`SatInbox::take`] didn't pay.
#[derive(Debug)]
pub enum PayError {
    /// The mint couldn't be reached or wouldn't quote: nothing spent.
    Mint(anyhow::Error),
    /// Too few sats for the invoice and fee reserve: nothing spent.
    Short { have: u64, need: u64 },
    /// The mint refused the proofs (spent, wrong keyset…): nothing spent.
    Refused(String),
    /// The melt was sent and failed: the mint may hold the proofs.
    Failed(String),
}

/// Check that `mint_url` is a mint this mine can take sats from: it
/// answers, and melts `sat` over Lightning (`bolt11`). Returns its name.
pub async fn check_sat_mint(mint_url: &str) -> Result<Option<String>, String> {
    let w = Wallet::new(
        mint_url,
        CurrencyUnit::Sat,
        Arc::new(
            cdk_sqlite::wallet::memory::empty()
                .await
                .map_err(|e| e.to_string())?,
        ),
        [0u8; 64],
        None,
    )
    .map_err(|e| e.to_string())?;
    let info = w
        .fetch_mint_info()
        .await
        .map_err(|e| format!("{mint_url} didn't answer as a Cashu mint: {e}"))?
        .ok_or_else(|| format!("{mint_url} didn't answer as a Cashu mint"))?;
    let bolt11 = PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Bolt11);
    let melts_sats = info
        .nuts
        .nut05
        .methods
        .iter()
        .any(|m| m.method == bolt11 && m.unit == CurrencyUnit::Sat);
    if !melts_sats || info.nuts.nut05.disabled {
        return Err(format!(
            "{mint_url} doesn't pay Lightning invoices with sats (NUT-05 bolt11, unit sat), so the mine couldn't turn its ecash into a payment"
        ));
    }
    Ok(info.name)
}

/// What an amount in sats needs on top for the paying mint's fee: the
/// largest fee reserve among `reserves`.
pub fn fee_allowance(reserves: &[u64]) -> u64 {
    reserves.iter().copied().max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_inbox_lives_in_the_data_dir_under_its_own_seed() {
        let dir = tempfile::tempdir().unwrap();
        let inbox = SatInbox::open(dir.path(), &[1u8; 64]).await.unwrap();
        assert!(dir.path().join("sat-inbox.sqlite").exists());
        assert_ne!(inbox.seed, [1u8; 64]);
        assert_eq!(
            inbox.seed,
            SatInbox::in_memory(&[1u8; 64]).await.unwrap().seed
        );
        assert!(format!("{inbox:?}").starts_with("SatInbox"));
        // Nothing answers here: no balance, no fee quote.
        let w1 = inbox.wallet("http://127.0.0.1:9").await.unwrap();
        let w2 = inbox.wallet("http://127.0.0.1:9").await.unwrap();
        assert_eq!(w1.mint_url, w2.mint_url);
        assert_eq!(inbox.balance("http://127.0.0.1:9").await.unwrap(), 0);
        assert!(inbox
            .fee_reserve("http://127.0.0.1:9", "lnbc1")
            .await
            .is_err());
        assert!(matches!(
            inbox
                .pay_invoice("http://127.0.0.1:9", "lnbc1", vec![])
                .await,
            Err(PayError::Mint(_))
        ));
        assert!(SatInbox::open(&dir.path().join("missing/dir"), &[1u8; 64])
            .await
            .is_err());
    }

    #[test]
    fn the_fee_allowance_is_the_largest_reserve() {
        assert_eq!(fee_allowance(&[]), 0);
        assert_eq!(fee_allowance(&[2, 5, 1]), 5);
    }
}
