//! Each miner's delivered hashes, kept in the ops database.
//!
//! [`hashu_proxy::deliveries::MinerDeliveries`] counts in memory as shares
//! are credited. With an ops database the mine adds what changed to table
//! `miner_deliveries` (one row per miner and redemption) every
//! [`FLUSH_EVERY`] and on shutdown, and loads the totals back on start.
//! What can't be written yet (the database is down) stays queued and is
//! added on a later try. Raw shares stay in the share log.
//!
//! A mine that journaled counts to `miner-deliveries.jsonl` before (#296)
//! imports that file once, then renames it `*.imported`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hashu_core::redemption::RedemptionId;
use hashu_proxy::deliveries::{Additions, MinerDeliveries};

use crate::ops_db::OpsDb;

/// How often counted hashes are added to the database.
pub const FLUSH_EVERY: Duration = Duration::from_secs(2);

/// How often a failed first load is tried again.
const LOAD_RETRY: Duration = Duration::from_secs(10);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS miner_deliveries (
    miner TEXT NOT NULL,
    redemption TEXT NOT NULL,
    hashes NUMERIC(39, 0) NOT NULL,
    PRIMARY KEY (miner, redemption)
);
";

/// `u128::MAX`: a total never grows past it.
const U128_MAX: &str = "340282366920938463463374607431768211455";

/// The ops database's copy of each miner's delivered hashes.
#[derive(Debug)]
pub struct DeliveryStore {
    db: OpsDb,
    counts: Arc<MinerDeliveries>,
    /// An old journal to rename once its counts are in the database.
    imported: std::sync::Mutex<Option<PathBuf>>,
}

impl DeliveryStore {
    /// Keep `counts` in the ops database at `url`. Counting is queued for
    /// it from now on.
    pub fn new(url: &str, counts: Arc<MinerDeliveries>) -> Self {
        counts.track_pending();
        Self {
            db: OpsDb::new(url, SCHEMA),
            counts,
            imported: Default::default(),
        }
    }

    /// Queue an old journal's counts (#296) for the database. The file is
    /// renamed once they are written.
    pub fn import_journal(&self, path: &Path) -> std::io::Result<usize> {
        if !path.exists() {
            return Ok(0);
        }
        let rows = MinerDeliveries::read_journal(path)?;
        let n = rows.len();
        self.counts.add_loaded(rows, true);
        *self.imported.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.to_path_buf());
        Ok(n)
    }

    /// Add the database's totals to the counts in memory.
    pub async fn load(&self) -> anyhow::Result<usize> {
        let rows = self
            .db
            .with(async |c| {
                c.query(
                    "SELECT miner, redemption, hashes::text FROM miner_deliveries",
                    &[],
                )
                .await
            })
            .await?;
        let parsed: Vec<(String, RedemptionId, u128)> = rows
            .into_iter()
            .filter_map(|r| {
                let id = r.get::<_, String>(1).parse::<RedemptionId>().ok()?;
                let h = r.get::<_, String>(2).parse::<u128>().ok()?;
                Some((r.get(0), id, h))
            })
            .collect();
        let n = parsed.len();
        self.counts.add_loaded(parsed, false);
        Ok(n)
    }

    /// Add what was counted since the last flush, in one transaction. On
    /// failure it stays queued.
    pub async fn flush(&self) -> anyhow::Result<usize> {
        let add: Additions = self.counts.take_pending();
        if add.is_empty() {
            self.rename_imported();
            return Ok(0);
        }
        let rows: Vec<(String, String, String)> = add
            .iter()
            .map(|((m, id), h)| (m.clone(), id.to_string(), h.to_string()))
            .collect();
        let r = self
            .db
            .with(async |c| {
                let tx = c.transaction().await?;
                let st = tx
                    .prepare(
                        "INSERT INTO miner_deliveries (miner, redemption, hashes)
                         VALUES ($1, $2, $3::text::numeric)
                         ON CONFLICT (miner, redemption) DO UPDATE
                         SET hashes = LEAST(miner_deliveries.hashes + EXCLUDED.hashes, $4::text::numeric)",
                    )
                    .await?;
                for (m, id, h) in &rows {
                    tx.execute(&st, &[m, id, h, &U128_MAX]).await?;
                }
                tx.commit().await
            })
            .await;
        match r {
            Ok(()) => {
                self.rename_imported();
                Ok(rows.len())
            }
            Err(e) => {
                self.counts.restore_pending(add);
                Err(e)
            }
        }
    }

    fn rename_imported(&self) {
        let Some(path) = self
            .imported
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return;
        };
        let to = path.with_extension("jsonl.imported");
        match std::fs::rename(&path, &to) {
            Ok(()) => {
                tracing::info!(from = %path.display(), to = %to.display(), "miner deliveries imported into the ops database")
            }
            Err(e) => {
                tracing::error!(path = %path.display(), error = %e, "imported miner deliveries but could not rename the journal; rename it before the next start")
            }
        }
    }

    /// Load the totals (retrying until the database answers), then add
    /// what is counted every [`FLUSH_EVERY`].
    pub async fn run(self: Arc<Self>) {
        loop {
            match self.load().await {
                Ok(n) => {
                    tracing::info!(rows = n, "miner deliveries loaded from the ops database");
                    break;
                }
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "miner deliveries: ops database unreachable; counting in memory");
                    tokio::time::sleep(LOAD_RETRY).await;
                }
            }
        }
        let mut tick = tokio::time::interval(FLUSH_EVERY);
        let mut failing = false;
        loop {
            tick.tick().await;
            match self.flush().await {
                Ok(_) if failing => {
                    failing = false;
                    tracing::info!("miner deliveries: ops database back");
                }
                Ok(_) => {}
                Err(e) if !failing => {
                    failing = true;
                    tracing::warn!(error = %format!("{e:#}"), "miner deliveries: could not save; kept in memory");
                }
                Err(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops_db::fresh_test_db;

    fn rid(n: u8) -> RedemptionId {
        RedemptionId::from_bytes([n; 16])
    }

    #[tokio::test]
    async fn counts_are_added_and_loaded_back() {
        let Some(url) = fresh_test_db("deliveries").await else {
            return;
        };
        let counts = Arc::new(MinerDeliveries::new());
        let s = DeliveryStore::new(&url, counts.clone());
        assert_eq!(s.load().await.unwrap(), 0);
        assert_eq!(s.flush().await.unwrap(), 0);
        counts.record("alice", rid(1), 10);
        counts.record("alice", rid(1), 5);
        counts.record("bob", rid(2), u128::MAX - 1);
        assert_eq!(s.flush().await.unwrap(), 2);
        counts.record("alice", rid(1), 1);
        counts.record("bob", rid(2), 5);
        assert_eq!(s.flush().await.unwrap(), 2);

        // A restart: totals come back from the database.
        let again = Arc::new(MinerDeliveries::new());
        let s2 = DeliveryStore::new(&url, again.clone());
        assert_eq!(s2.load().await.unwrap(), 2);
        assert_eq!(again.delivered("alice", &rid(1)), 16);
        assert_eq!(again.delivered("bob", &rid(2)), u128::MAX);
        // Loading doesn't queue them to be added twice.
        assert_eq!(s2.flush().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn an_old_journal_is_imported_once() {
        let Some(url) = fresh_test_db("deliveries_import").await else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("miner-deliveries.jsonl");
        {
            let d = MinerDeliveries::new();
            d.persist_to(&path).unwrap();
            d.record("alice", rid(1), 7);
        }
        let counts = Arc::new(MinerDeliveries::new());
        let s = DeliveryStore::new(&url, counts.clone());
        assert_eq!(s.import_journal(&path).unwrap(), 1);
        assert_eq!(s.import_journal(&dir.path().join("none.jsonl")).unwrap(), 0);
        assert_eq!(counts.delivered("alice", &rid(1)), 7);
        s.flush().await.unwrap();
        assert!(!path.exists());
        assert!(dir.path().join("miner-deliveries.jsonl.imported").exists());

        let again = Arc::new(MinerDeliveries::new());
        let s2 = DeliveryStore::new(&url, again.clone());
        s2.load().await.unwrap();
        assert_eq!(s2.import_journal(&path).unwrap(), 0);
        assert_eq!(again.delivered("alice", &rid(1)), 7);
    }

    #[tokio::test]
    async fn counts_wait_while_the_database_is_down() {
        // Nothing listens on port 1.
        let counts = Arc::new(MinerDeliveries::new());
        let s = DeliveryStore::new("postgres://hashu:x@127.0.0.1:1/ops", counts.clone());
        counts.record("alice", rid(1), 3);
        assert!(s.load().await.is_err());
        assert!(s.flush().await.is_err());
        // Still queued, and still counted.
        assert_eq!(counts.take_pending().len(), 1);
        assert_eq!(counts.delivered("alice", &rid(1)), 3);
    }
}
