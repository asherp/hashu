//! The last off-droplet backup, for the dashboard and the operator app.
//!
//! The `backup` compose service (deploy/backup.sh) adds a row to table
//! `backups` in the ops database after each run: when it ran, its size,
//! and the error if it failed. The mine only reads them. The bucket key
//! and passphrase stay in the backup service's environment.
//!
//! "Back up now" adds a row to `backup_requests`; the backup job checks for
//! one every 30 s, marks it started, and runs.

use std::sync::Mutex;

use serde_json::{json, Value};

use crate::ops_db::OpsDb;

/// Also created by deploy/backup.sh; keep the two the same.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS backups (
    name TEXT PRIMARY KEY,
    started_ms BIGINT NOT NULL,
    finished_ms BIGINT NOT NULL,
    ok BOOLEAN NOT NULL,
    bytes BIGINT,
    error TEXT
);
CREATE TABLE IF NOT EXISTS backup_requests (
    id BIGSERIAL PRIMARY KEY,
    requested_ms BIGINT NOT NULL,
    started_ms BIGINT
);
";

/// A nightly job: warn once the last good backup is older than this.
pub const LATE_MS: i64 = 36 * 3600 * 1000;

/// How long a read is reused (the dashboard polls every few seconds).
const CACHE_MS: i64 = 10_000;

/// One run of the backup job.
#[derive(Debug, Clone, PartialEq)]
pub struct BackupRun {
    pub name: String,
    pub started_ms: i64,
    pub finished_ms: i64,
    pub ok: bool,
    pub bytes: Option<i64>,
    pub error: Option<String>,
}

impl BackupRun {
    fn json(&self) -> Value {
        json!({
            "name": self.name,
            "started_ms": self.started_ms,
            "finished_ms": self.finished_ms,
            "ok": self.ok,
            "bytes": self.bytes,
            "error": self.error,
        })
    }
}

/// What the dashboard shows: the latest run, the latest good one, and a
/// warning when the latest failed (`failed`) or the latest good one is
/// over [`LATE_MS`] old (`late`). No runs: not set up, no warning.
pub fn status_json(
    last: Option<&BackupRun>,
    last_ok: Option<&BackupRun>,
    request: Option<&BackupRequest>,
    now_ms: i64,
) -> Value {
    let warning = match (last, last_ok) {
        (Some(l), _) if !l.ok => Some("failed"),
        (_, Some(ok)) if now_ms - ok.finished_ms > LATE_MS => Some("late"),
        _ => None,
    };
    // A request is open until a run finishes after it started.
    let request = request.and_then(|r| match r.started_ms {
        None => Some(json!({ "state": "waiting", "requested_ms": r.requested_ms })),
        Some(s) if last.is_none_or(|l| l.finished_ms < s) => Some(json!({
            "state": "running",
            "requested_ms": r.requested_ms,
            "started_ms": s,
        })),
        Some(_) => None,
    });
    json!({
        "last": last.map(BackupRun::json),
        "last_ok": last_ok.map(BackupRun::json),
        "warning": warning,
        "late_after_ms": LATE_MS,
        // "Back up now" not done yet: `waiting` for the backup job to take
        // it, or `running`; null otherwise.
        "request": request,
    })
}

/// The latest "back up now".
#[derive(Debug, Clone, PartialEq)]
pub struct BackupRequest {
    pub requested_ms: i64,
    pub started_ms: Option<i64>,
}

/// Reads the backup job's rows from the ops database.
#[derive(Debug)]
pub struct BackupLog {
    db: OpsDb,
    cache: Mutex<Option<(i64, Value)>>,
}

fn row(r: &tokio_postgres::Row) -> BackupRun {
    BackupRun {
        name: r.get(0),
        started_ms: r.get(1),
        finished_ms: r.get(2),
        ok: r.get(3),
        bytes: r.get(4),
        error: r.get(5),
    }
}

impl BackupLog {
    pub fn new(url: &str) -> Self {
        Self {
            db: OpsDb::new(url, SCHEMA),
            cache: Mutex::new(None),
        }
    }

    /// The latest run, the latest good run and the latest request.
    pub async fn latest(
        &self,
    ) -> anyhow::Result<(Option<BackupRun>, Option<BackupRun>, Option<BackupRequest>)> {
        const COLS: &str = "name, started_ms, finished_ms, ok, bytes, error";
        self.db
            .with(async |c| {
                let last = c
                    .query_opt(
                        &format!("SELECT {COLS} FROM backups ORDER BY finished_ms DESC LIMIT 1"),
                        &[],
                    )
                    .await?;
                let ok = c
                    .query_opt(
                        &format!(
                            "SELECT {COLS} FROM backups WHERE ok ORDER BY finished_ms DESC LIMIT 1"
                        ),
                        &[],
                    )
                    .await?;
                let req = c
                    .query_opt(
                        "SELECT requested_ms, started_ms FROM backup_requests ORDER BY id DESC LIMIT 1",
                        &[],
                    )
                    .await?
                    .map(|r| BackupRequest {
                        requested_ms: r.get(0),
                        started_ms: r.get(1),
                    });
                Ok((last.as_ref().map(row), ok.as_ref().map(row), req))
            })
            .await
    }

    /// Ask the backup job to back up now. One already waiting is enough.
    pub async fn request(&self, now_ms: i64) -> anyhow::Result<()> {
        self.db
            .with(async |c| {
                c.execute(
                    "INSERT INTO backup_requests (requested_ms) SELECT $1
                     WHERE NOT EXISTS (SELECT 1 FROM backup_requests WHERE started_ms IS NULL)",
                    &[&now_ms],
                )
                .await
            })
            .await?;
        *self.cache.lock().unwrap() = None;
        Ok(())
    }

    /// [`status_json`], read at most every [`CACHE_MS`]; `{"error": …}`
    /// while the database can't be read.
    pub async fn status(&self, now_ms: i64) -> Value {
        if let Some((at, v)) = self.cache.lock().unwrap().as_ref() {
            if now_ms - at < CACHE_MS {
                return v.clone();
            }
        }
        let v = match self.latest().await {
            Ok((last, ok, req)) => status_json(last.as_ref(), ok.as_ref(), req.as_ref(), now_ms),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "read backups");
                return json!({ "error": "ops database unreachable" });
            }
        };
        *self.cache.lock().unwrap() = Some((now_ms, v.clone()));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops_db::fresh_test_db;

    fn run(name: &str, finished_ms: i64, ok: bool) -> BackupRun {
        BackupRun {
            name: name.into(),
            started_ms: finished_ms - 1000,
            finished_ms,
            ok,
            bytes: ok.then_some(4096),
            error: (!ok).then(|| "rclone: 401".into()),
        }
    }

    #[test]
    fn warns_on_a_failed_or_late_backup() {
        let day = 24 * 3600 * 1000;
        let good = run("a", 10 * day, true);
        let bad = run("b", 11 * day, false);
        let s = status_json(None, None, None, 10 * day);
        assert_eq!(s["warning"], Value::Null);
        assert_eq!(s["last"], Value::Null);
        let s = status_json(Some(&good), Some(&good), None, 11 * day);
        assert_eq!(s["warning"], Value::Null);
        assert_eq!(s["last"]["bytes"], 4096);
        let s = status_json(Some(&good), Some(&good), None, 10 * day + LATE_MS + 1);
        assert_eq!(s["warning"], "late");
        let s = status_json(Some(&bad), Some(&good), None, 11 * day);
        assert_eq!(s["warning"], "failed");
        assert_eq!(s["last"]["error"], "rclone: 401");
        assert_eq!(s["last_ok"]["name"], "a");
        let s = status_json(Some(&bad), None, None, 11 * day);
        assert_eq!(s["warning"], "failed");
        assert_eq!(s["request"], Value::Null);
    }

    #[test]
    fn a_request_waits_then_runs_until_a_backup_finishes() {
        let day = 24 * 3600 * 1000;
        let good = run("a", 10 * day, true);
        let waiting = BackupRequest {
            requested_ms: 11 * day,
            started_ms: None,
        };
        let s = status_json(Some(&good), Some(&good), Some(&waiting), 11 * day);
        assert_eq!(s["request"]["state"], "waiting");
        assert_eq!(s["request"]["requested_ms"], 11 * day);
        let running = BackupRequest {
            started_ms: Some(11 * day + 30_000),
            ..waiting
        };
        let s = status_json(Some(&good), Some(&good), Some(&running), 11 * day);
        assert_eq!(s["request"]["state"], "running");
        let s = status_json(None, None, Some(&running), 11 * day);
        assert_eq!(s["request"]["state"], "running");
        let done = run("b", 11 * day + 60_000, true);
        let s = status_json(Some(&done), Some(&done), Some(&running), 11 * day);
        assert_eq!(s["request"], Value::Null);
    }

    #[tokio::test]
    async fn reads_the_backup_jobs_rows() {
        let Some(url) = fresh_test_db("backups").await else {
            return;
        };
        let log = BackupLog::new(&url);
        let (last, ok, req) = log.latest().await.unwrap();
        assert!(last.is_none() && ok.is_none() && req.is_none());
        // What deploy/backup.sh writes.
        log.db
            .with(async |c| {
                c.batch_execute(
                    "INSERT INTO backups VALUES ('20261229T090000Z', 1000, 2000, true, 4096, NULL);
                     INSERT INTO backups VALUES ('20261230T090000Z', 3000, 4000, false, NULL, 'rclone: 401');",
                )
                .await
            })
            .await
            .unwrap();
        let (last, ok, _) = log.latest().await.unwrap();
        assert_eq!(last.unwrap().error.as_deref(), Some("rclone: 401"));
        assert_eq!(ok.as_ref().unwrap().name, "20261229T090000Z");
        assert_eq!(ok.unwrap().bytes, Some(4096));
        let s = log.status(5000).await;
        assert_eq!(s["warning"], "failed");
        // Cached: a new row shows after a minute.
        log.db
            .with(async |c| {
                c.batch_execute(
                    "INSERT INTO backups VALUES ('20261231T090000Z', 5000, 6000, true, 8192, NULL)",
                )
                .await
            })
            .await
            .unwrap();
        assert_eq!(log.status(6000).await["warning"], "failed");
        let s = log.status(6000 + CACHE_MS).await;
        assert_eq!(s["warning"], Value::Null);
        assert_eq!(s["last"]["bytes"], 8192);
        // Back up now: one waiting request, however often it's pressed;
        // the status shows it at once.
        log.request(7000).await.unwrap();
        log.request(7100).await.unwrap();
        let s = log.status(7100).await;
        assert_eq!(s["request"]["state"], "waiting");
        assert_eq!(s["request"]["requested_ms"], 7000);
        let n: i64 = log
            .db
            .with(async |c| {
                let r = c
                    .query_one("SELECT count(*) FROM backup_requests", &[])
                    .await?;
                Ok(r.get(0))
            })
            .await
            .unwrap();
        assert_eq!(n, 1);
        // What deploy/backup.sh does when it takes it.
        log.db
            .with(async |c| {
                c.batch_execute(
                    "UPDATE backup_requests SET started_ms = 8000 WHERE started_ms IS NULL",
                )
                .await
            })
            .await
            .unwrap();
        let (_, _, req) = log.latest().await.unwrap();
        assert_eq!(req.unwrap().started_ms, Some(8000));
        log.request(9000).await.unwrap();
        let (_, _, req) = log.latest().await.unwrap();
        assert_eq!(req.unwrap().requested_ms, 9000);
    }

    #[tokio::test]
    async fn an_unreachable_database_says_so() {
        let log = BackupLog::new("postgres://nobody@127.0.0.1:1/none");
        assert_eq!(log.status(0).await["error"], "ops database unreachable");
        assert!(log.request(0).await.is_err());
    }
}
