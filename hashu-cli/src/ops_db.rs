//! A connection to the ops database (Postgres, `HASHU_OPS_DATABASE_URL`)
//! that connects on first use and again after it drops.
//!
//! The mine keeps its own records there, next to the dashboard's tables
//! (see [`crate::telemetry`]): the shared mine's offers and sales
//! ([`crate::shared_mine`]) and each miner's delivered hashes
//! ([`crate::deliveries_db`]). CDK's database stays apart.

use anyhow::Context;
use tokio::sync::Mutex;
use tokio_postgres::{Client, NoTls};

/// One lazily opened connection, with the tables `schema` creates.
pub struct OpsDb {
    url: String,
    schema: &'static str,
    client: Mutex<Option<Client>>,
}

impl std::fmt::Debug for OpsDb {
    // The URL carries the database password: left out.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpsDb").finish_non_exhaustive()
    }
}

impl OpsDb {
    /// Connects to `url` on first use and runs `schema` (idempotent DDL)
    /// on each new connection.
    pub fn new(url: &str, schema: &'static str) -> Self {
        Self {
            url: url.to_string(),
            schema,
            client: Mutex::new(None),
        }
    }

    async fn connect(&self) -> anyhow::Result<Client> {
        let (client, conn) = tokio_postgres::connect(&self.url, NoTls)
            .await
            .context("connect to the ops database")?;
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                tracing::warn!(error = %e, "ops database connection closed");
            }
        });
        client
            .batch_execute(self.schema)
            .await
            .context("create ops database tables")?;
        Ok(client)
    }

    /// Run `f` on a live connection, connecting first if needed. A failed
    /// call drops the connection so the next one reconnects.
    pub async fn with<T>(
        &self,
        f: impl AsyncFnOnce(&mut Client) -> Result<T, tokio_postgres::Error>,
    ) -> anyhow::Result<T> {
        let mut guard = self.client.lock().await;
        if guard.as_ref().is_none_or(Client::is_closed) {
            *guard = Some(self.connect().await?);
        }
        let Some(c) = guard.as_mut() else {
            anyhow::bail!("no ops database connection");
        };
        match f(c).await {
            Ok(v) => Ok(v),
            Err(e) => {
                *guard = None;
                Err(e).context("ops database")
            }
        }
    }
}

/// A database of its own for one test, on the server `HASHU_TEST_OPS_DB`
/// names (CI runs one); `None` skips the test.
#[cfg(test)]
pub(crate) async fn fresh_test_db(name: &str) -> Option<String> {
    let url = std::env::var("HASHU_TEST_OPS_DB").ok()?;
    let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(conn);
    let db = format!("hashu_test_{name}");
    for sql in [
        format!("DROP DATABASE IF EXISTS {db}"),
        format!("CREATE DATABASE {db}"),
    ] {
        client.batch_execute(&sql).await.unwrap();
    }
    let (base, _) = url.rsplit_once('/').unwrap();
    Some(format!("{base}/{db}"))
}
