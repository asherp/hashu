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

use std::collections::HashMap;
use std::sync::Arc;

use cdk::nuts::{CurrencyUnit, PaymentMethod};
use cdk::wallet::Wallet;
use tokio::sync::Mutex;

/// The database type the wallets share.
type Db = Arc<dyn cdk::cdk_database::WalletDatabase<cdk::cdk_database::Error> + Send + Sync>;

/// The mine's wallets at the sat mints it trusts.
pub struct SatInbox {
    db: Db,
    seed: [u8; 64],
    wallets: Mutex<HashMap<String, Wallet>>,
}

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
        }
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

    async fn all_unspent(&self, w: &Wallet, proofs: &cdk::nuts::Proofs) -> Result<bool, PayError> {
        let states = w
            .check_proofs_spent(proofs.clone())
            .await
            .map_err(|e| PayError::Mint(e.into()))?;
        Ok(states.iter().all(|s| s.state == cdk::nuts::State::Unspent))
    }
}

/// Why [`SatInbox::pay_invoice`] didn't pay.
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
