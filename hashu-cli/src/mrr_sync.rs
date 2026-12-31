//! MiningRigRentals capacity sync, with credentials the operator can change
//! while the mint runs.
//!
//! The account's active rentals become capacity (see
//! `hashu_mint::capacity`). Credentials come from `MRR_API_KEY` /
//! `MRR_API_SECRET` / `HASHU_MRR_RENTAL_IDS` at start, or from the operator
//! GUI, which saves them to `mrr.json` in the data dir (mode 0600). Like the
//! other GUI settings a saved choice wins over the env, including a saved
//! "disconnected": delete `mrr.json` to go back to the env.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hashu_mint::capacity::{now_ms, CapacityBook, Rental};
use hashu_mint::oracle::mrr::{MrrAccount, RentalPool, DEFAULT_ALGO};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

/// An MRR API key pair and which rentals to count.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct MrrCredentials {
    pub key: String,
    pub secret: String,
    /// Only these rental ids; empty counts every active rental.
    #[serde(default)]
    pub rental_ids: Vec<String>,
}

impl std::fmt::Debug for MrrCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MrrCredentials")
            .field("key", &key_hint(&self.key))
            .field("rental_ids", &self.rental_ids)
            .finish_non_exhaustive()
    }
}

impl MrrCredentials {
    /// Trimmed, or `None` when key or secret is blank.
    pub fn new(key: &str, secret: &str, rental_ids: &[String]) -> Option<Self> {
        let (key, secret) = (key.trim(), secret.trim());
        if key.is_empty() || secret.is_empty() {
            return None;
        }
        Some(Self {
            key: key.to_string(),
            secret: secret.to_string(),
            rental_ids: rental_ids
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        })
    }
}

/// What `mrr.json` holds: the operator's choice, `None` = disconnected.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    credentials: Option<MrrCredentials>,
}

/// Where the running credentials came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Env,
    Gui,
}

/// What the GUI shows. Never the secret, and only the key's last 4.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MrrStatus {
    pub connected: bool,
    pub source: Option<Source>,
    pub key_hint: Option<String>,
    pub rental_ids: Vec<String>,
    /// Each followed rental's pool worker names (pools in priority
    /// order), by rental id, as of the last sync: the chart ties a rig to
    /// its rental by these.
    pub workers: BTreeMap<String, Vec<String>>,
}

/// What [`MrrSync::name_workers`] did to one rental.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Named {
    pub id: String,
    pub rig_name: String,
    /// Its worker on this mine now (`None`: it has no pool here).
    pub worker: Option<String>,
    /// `named`, `already` (kept its own name), `no_pool_here` or `failed`.
    pub result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The worker part of a Stratum user: after its first dot, or all of it.
fn worker_part(user: &str) -> &str {
    user.split_once('.').map_or(user, |(_, w)| w)
}

/// `user` with the part after its first dot replaced by `picked`
/// (`hashu.mrr` + `mrr-accio-lumos` -> `hashu.mrr-accio-lumos`).
pub fn worker_for(user: &str, picked: &str) -> String {
    match user.split_once('.') {
        Some((account, _)) => format!("{account}.{picked}"),
        None => picked.to_string(),
    }
}

struct Running {
    creds: Option<MrrCredentials>,
    source: Option<Source>,
    task: Option<JoinHandle<()>>,
}

pub struct MrrSync {
    capacity: Arc<CapacityBook>,
    /// Each followed rental's pools, as of the last sync.
    pools: Arc<Mutex<BTreeMap<String, Vec<RentalPool>>>>,
    base: String,
    every: Duration,
    path: Option<PathBuf>,
    running: Mutex<Running>,
}

impl std::fmt::Debug for MrrSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MrrSync")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

fn key_hint(key: &str) -> String {
    let tail: String = key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

impl MrrSync {
    /// Start syncing with the saved credentials if `path` has any choice
    /// saved, else with `env`. Needs a Tokio runtime when there are some.
    pub fn start(
        capacity: Arc<CapacityBook>,
        base: String,
        every: Duration,
        path: Option<PathBuf>,
        env: Option<MrrCredentials>,
    ) -> anyhow::Result<Arc<Self>> {
        let saved = match &path {
            Some(p) => match std::fs::read(p) {
                Ok(b) => Some(
                    serde_json::from_slice::<Saved>(&b)
                        .map_err(|e| anyhow::anyhow!("parse {}: {e}", p.display()))?,
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(anyhow::anyhow!("read {}: {e}", p.display())),
            },
            None => None,
        };
        let (creds, source) = match saved {
            Some(s) => {
                if env.is_some() {
                    tracing::info!(
                        "MRR credentials saved in the operator GUI override MRR_API_KEY"
                    );
                }
                (s.credentials, Some(Source::Gui))
            }
            None => (env, Some(Source::Env)),
        };
        let sync = Arc::new(Self {
            capacity,
            pools: Arc::default(),
            base,
            every: every.max(Duration::from_secs(15)),
            path,
            running: Mutex::new(Running {
                creds: None,
                source: None,
                task: None,
            }),
        });
        sync.run(creds, source);
        Ok(sync)
    }

    /// Replace the running credentials (`None` disconnects) and save the
    /// choice so it survives a restart.
    pub fn set(&self, creds: Option<MrrCredentials>) -> anyhow::Result<()> {
        self.save(&Saved {
            credentials: creds.clone(),
        })?;
        self.run(creds, Some(Source::Gui));
        Ok(())
    }

    pub fn status(&self) -> MrrStatus {
        let r = self.running.lock().unwrap();
        MrrStatus {
            connected: r.creds.is_some(),
            source: r.creds.as_ref().and(r.source),
            key_hint: r.creds.as_ref().map(|c| key_hint(&c.key)),
            rental_ids: r
                .creds
                .as_ref()
                .map(|c| c.rental_ids.clone())
                .unwrap_or_default(),
            workers: self
                .pools
                .lock()
                .unwrap()
                .iter()
                .map(|(id, ps)| (id.clone(), ps.iter().map(|p| p.user.clone()).collect()))
                .collect(),
        }
    }

    /// Give each followed rental's pool on this mine a worker name of its
    /// own (`hashu.mrr` -> `hashu.mrr-accio-lumos`, the name part from
    /// `pick`), so the chart can tell rentals apart. Names carry no rental
    /// id, since idle rigs pass them on to the default pool; which rental
    /// has which name is read back from MRR on each sync. A pool is this mine's when its host
    /// is `host` (the Stratum address) or its worker is one of `users`
    /// (Stratum users seen here). The password and the other pools stay.
    /// Needs a key with MRR's rent permission.
    pub async fn name_workers(
        &self,
        host: Option<&str>,
        users: &HashSet<String>,
        mut pick: impl FnMut(&str, &HashSet<String>) -> String,
    ) -> Result<Vec<Named>, String> {
        let Some(creds) = self.current() else {
            return Err("MRR isn't connected.".into());
        };
        let account = self.account(&creds);
        let perms = account.permissions().await.map_err(|e| e.to_string())?;
        if !perms.rent {
            return Err(
                "This MRR key lacks the rent permission, so it can't change rentals.".into(),
            );
        }
        let rentals: Vec<_> = account
            .active_rentals()
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|r| creds.rental_ids.is_empty() || creds.rental_ids.contains(&r.id))
            .collect();
        let ids: Vec<String> = rentals.iter().map(|r| r.id.clone()).collect();
        let mut pools: BTreeMap<String, Vec<RentalPool>> = account
            .rental_pools(&ids)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect();
        let ours = |p: &RentalPool| {
            host.is_some_and(|h| p.host.eq_ignore_ascii_case(h)) || users.contains(&p.user)
        };
        // Worker names in use (after the account's dot), so a new one never
        // repeats one.
        let mut taken: HashSet<String> = users
            .iter()
            .chain(pools.values().flatten().map(|p| &p.user))
            .map(|u| worker_part(u).to_string())
            .collect();
        // A worker that only one rental uses here keeps its name; of rentals
        // sharing one, the first keeps it. So pressing again changes nothing.
        let mut kept: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for r in rentals {
            let list = pools.entry(r.id.clone()).or_default();
            let Some(i) = list.iter().position(&ours) else {
                out.push(Named {
                    id: r.id,
                    rig_name: r.rig_name,
                    worker: None,
                    result: "no_pool_here",
                    error: None,
                });
                continue;
            };
            if kept.insert(list[i].user.clone()) {
                out.push(Named {
                    id: r.id,
                    rig_name: r.rig_name,
                    worker: Some(list[i].user.clone()),
                    result: "already",
                    error: None,
                });
                continue;
            }
            let user = &list[i].user;
            let prefix = worker_part(user).split('-').next().unwrap_or_default();
            let picked = pick(prefix, &taken);
            taken.insert(picked.clone());
            let want = worker_for(user, &picked);
            let mut p = list[i].clone();
            p.user = want.clone();
            let named = match account.set_rental_pool(&r.id, &p).await {
                Ok(()) => {
                    tracing::info!(rental = %r.id, worker = %want, "operator named an MRR rental's worker");
                    list[i] = p;
                    Named {
                        id: r.id,
                        rig_name: r.rig_name,
                        worker: Some(want),
                        result: "named",
                        error: None,
                    }
                }
                Err(e) => Named {
                    id: r.id,
                    rig_name: r.rig_name,
                    worker: Some(list[i].user.clone()),
                    result: "failed",
                    error: Some(e.to_string()),
                },
            };
            out.push(named);
        }
        *self.pools.lock().unwrap() = pools;
        Ok(out)
    }

    /// The running credentials, secret included (server side only).
    pub fn current(&self) -> Option<MrrCredentials> {
        self.running.lock().unwrap().creds.clone()
    }

    /// A client for `creds`, to check them before saving.
    pub fn account(&self, creds: &MrrCredentials) -> MrrAccount {
        MrrAccount::with_base(
            self.base.clone(),
            DEFAULT_ALGO.into(),
            creds.key.clone(),
            creds.secret.clone(),
        )
    }

    fn save(&self, s: &Saved) -> anyhow::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(s)?;
        {
            use std::io::Write;
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600);
            }
            let mut f = o
                .open(&tmp)
                .map_err(|e| anyhow::anyhow!("write {}: {e}", tmp.display()))?;
            f.write_all(&body)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)
            .map_err(|e| anyhow::anyhow!("write {}: {e}", path.display()))?;
        Ok(())
    }

    fn run(&self, creds: Option<MrrCredentials>, source: Option<Source>) {
        let mut r = self.running.lock().unwrap();
        if let Some(t) = r.task.take() {
            t.abort();
        }
        // A different account (or none): its old rentals no longer count.
        let changed = r.creds.is_some() && r.creds != creds;
        if changed || creds.is_none() {
            self.capacity.reset_mrr(creds.is_some());
            self.pools.lock().unwrap().clear();
        }
        r.source = source;
        r.creds = creds.clone();
        let Some(creds) = creds else {
            tracing::info!("MRR capacity sync off");
            return;
        };
        self.capacity.enable_mrr();
        tracing::info!(key = %key_hint(&creds.key), rental_ids = ?creds.rental_ids, "capacity from MRR active rentals");
        let account = self.account(&creds);
        let capacity = self.capacity.clone();
        let pools = self.pools.clone();
        let every = self.every;
        let ids = creds.rental_ids;
        r.task = Some(tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            loop {
                tick.tick().await;
                let result = account.active_rentals().await.map(|list| {
                    list.into_iter()
                        .filter(|r| ids.is_empty() || ids.contains(&r.id))
                        .collect::<Vec<_>>()
                });
                // Each rental's pools, for its worker names; kept as they
                // were when the call fails.
                if let Ok(list) = &result {
                    let followed: Vec<String> = list.iter().map(|r| r.id.clone()).collect();
                    match account.rental_pools(&followed).await {
                        Ok(p) => *pools.lock().unwrap() = p.into_iter().collect(),
                        Err(e) => tracing::warn!(error = %e, "mrr rental pools sync failed"),
                    }
                }
                let result = result
                    .map(|list| {
                        list.into_iter()
                            .map(|r| Rental {
                                id: r.id,
                                label: r.rig_name,
                                ths: r.ths,
                                end_ms: (r.end_unix * 1000.0).max(0.0) as u64,
                                sats_per_th: r.sats_per_th,
                            })
                            .collect::<Vec<_>>()
                    })
                    .map_err(|e| e.to_string());
                match &result {
                    Ok(r) => tracing::debug!(rentals = r.len(), "mrr rentals synced"),
                    Err(e) => tracing::warn!(error = %e, "mrr rental sync failed"),
                }
                capacity.set_mrr(result, now_ms());
            }
        }));
    }
}

impl Drop for MrrSync {
    fn drop(&mut self) {
        if let Some(t) = self.running.get_mut().unwrap().task.take() {
            t.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(key: &str) -> MrrCredentials {
        MrrCredentials::new(key, "s3cret", &[" 12 ".into(), "".into()]).unwrap()
    }

    // An unroutable base so the sync task never reaches a real API.
    const BASE: &str = "http://127.0.0.1:9";

    #[tokio::test]
    async fn syncs_the_running_rentals_it_was_told_to_follow() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let end = (now_ms() / 1000 + 7200) as f64;
        Mock::given(method("GET"))
            .and(path("/rental"))
            .and(query_param("type", "active"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": { "rentals": [
                    { "id": "12", "end_unix": end, "rig": { "name": "big rig" },
                      "hashrate": { "advertised": { "hash": 3.0, "type": "th" } },
                      "price_converted": { "type": "ph", "advertised": "0.0005", "currency": "BTC" } },
                    { "id": "13", "end_unix": end,
                      "hashrate": { "advertised": { "hash": 9.0, "type": "th" } } },
                ] }
            })))
            .mount(&server)
            .await;
        let cap = Arc::new(CapacityBook::new());
        let s = MrrSync::start(
            cap.clone(),
            server.uri(),
            Duration::from_secs(3600),
            None,
            Some(creds("key-BBBB")),
        )
        .unwrap();
        assert!(format!("{s:?}").contains("MrrSync"));
        let mut snap = cap.snapshot(now_ms());
        for _ in 0..100 {
            if snap.mrr_synced_ms.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            snap = cap.snapshot(now_ms());
        }
        // Only rental 12 is followed.
        let mrr: Vec<_> = snap.rentals.iter().filter(|r| r.source == "mrr").collect();
        assert_eq!(mrr.len(), 1, "{:?}", snap.rentals);
        assert_eq!(mrr[0].rental.label, "big rig");
        assert_eq!(mrr[0].rental.ths, 3.0);
        // What it cost comes along, MRR's fee included.
        let cost = mrr[0].rental.sats_per_th.unwrap();
        assert!(
            (cost - 50_000.0 / 1e3 / 86_400.0 * 1.03).abs() < 1e-12,
            "{cost}"
        );

        // A refusal is kept as the error, with the last good list.
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": false, "data": { "message": "Bad Nonce" }
            })))
            .mount(&server)
            .await;
        s.set(Some(creds("key-CCCC"))).unwrap();
        let mut snap = cap.snapshot(now_ms());
        for _ in 0..100 {
            if snap.mrr_error.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            snap = cap.snapshot(now_ms());
        }
        assert!(snap.mrr_error.unwrap().contains("Bad Nonce"));
    }

    #[tokio::test]
    async fn names_each_rentals_worker_on_this_mine() {
        use wiremock::matchers::{body_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let ok = |data: serde_json::Value| {
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "success": true, "data": data }))
        };
        let end = (now_ms() / 1000 + 7200) as f64;
        let rental = |id: &str, name: &str| {
            serde_json::json!({ "id": id, "end_unix": end, "rig": { "name": name },
                "hashrate": { "advertised": { "hash": 67.0, "type": "th" } } })
        };
        Mock::given(method("GET"))
            .and(path("/whoami"))
            .respond_with(ok(serde_json::json!({ "permissions": { "rent": "yes" } })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rental"))
            .respond_with(ok(serde_json::json!({ "rentals": [
                rental("1", "SN.2"), rental("2", "SN.1"), rental("3", "T21"), rental("4", "S9"),
                rental("5", "S19"),
            ] })))
            .mount(&server)
            .await;
        let pool = |prio: u8, host: &str, user: &str| serde_json::json!({ "priority": prio, "host": host, "port": 3333, "user": user, "pass": "pw" });
        Mock::given(method("GET"))
            .and(path("/rental/1;2;3;4;5/pool"))
            .respond_with(ok(serde_json::json!([
                // Backup first, this mine (by host) second.
                { "rigid": "1", "pools": [pool(0, "other.pool", "me.x"), pool(1, "MINE.example", "op.mrr")] },
                // Another host, but a worker seen here.
                { "rigid": "2", "pools": [pool(0, "10.0.0.1", "op.mrr")] },
                { "rigid": "3", "pools": [pool(0, "mine.example", "op.mrr-nox")] },
                { "rigid": "4", "pools": [pool(0, "other.pool", "me.x")] },
                { "rigid": "5", "pools": [pool(0, "mine.example", "op.mrr")] },
            ])))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rental/2/pool/0"))
            .respond_with(ok(serde_json::json!({ "id": "2", "success": false })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rental/5/pool/0"))
            .and(body_json(serde_json::json!({ "host": "mine.example", "port": 3333, "user": "op.mrr-lumos", "pass": "pw" })))
            .respond_with(ok(serde_json::json!({ "id": "5", "success": true })))
            .expect(1)
            .mount(&server)
            .await;
        let cap = Arc::new(CapacityBook::new());
        let s = MrrSync::start(
            cap,
            server.uri(),
            Duration::from_secs(3600),
            None,
            Some(MrrCredentials::new("k", "s", &[]).unwrap()),
        )
        .unwrap();
        let users: HashSet<String> = ["op.mrr".to_string()].into();
        // Picks the first of these not yet in use.
        let pick = |prefix: &str, taken: &HashSet<String>| {
            ["nox", "accio", "lumos"]
                .into_iter()
                .map(|w| format!("{prefix}-{w}"))
                .find(|w| !taken.contains(w))
                .unwrap()
        };
        let named = s
            .name_workers(Some("mine.example"), &users, pick)
            .await
            .unwrap();
        let got: Vec<_> = named
            .iter()
            .map(|n| (n.id.as_str(), n.result, n.worker.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                // The first of the rentals sharing op.mrr keeps it.
                ("1", "already", Some("op.mrr")),
                ("2", "failed", Some("op.mrr")),
                ("3", "already", Some("op.mrr-nox")),
                ("4", "no_pool_here", None),
                // nox was in use and accio went to the failed try.
                ("5", "named", Some("op.mrr-lumos")),
            ]
        );
        assert!(named[1].error.is_some());
        // The status lists each rental's workers, renamed ones too.
        let w = s.status().workers;
        assert_eq!(w["1"], vec!["me.x".to_string(), "op.mrr".to_string()]);
        assert_eq!(w["5"], vec!["op.mrr-lumos".to_string()]);

        // Without the rent permission nothing is changed.
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/whoami"))
            .respond_with(ok(serde_json::json!({ "permissions": { "rent": "no" } })))
            .mount(&server)
            .await;
        let e = s.name_workers(None, &users, pick).await.unwrap_err();
        assert!(e.contains("rent permission"), "{e}");
        // Not connected.
        s.set(None).unwrap();
        assert_eq!(
            s.name_workers(None, &users, pick).await.unwrap_err(),
            "MRR isn't connected."
        );
        assert_eq!(worker_for("a.b", "mrr-x-y"), "a.mrr-x-y");
        assert_eq!(worker_for("a.b.c", "mrr-x-y"), "a.mrr-x-y");
        assert_eq!(worker_for("ab", "mrr-x-y"), "mrr-x-y");
    }

    #[test]
    fn unreadable_saved_settings_are_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mrr.json");
        std::fs::write(&path, "not json").unwrap();
        let cap = Arc::new(CapacityBook::new());
        let every = Duration::from_secs(3600);
        assert!(MrrSync::start(cap.clone(), BASE.into(), every, Some(path), None).is_err());
        // A directory can't be read as a file.
        let dir_path = dir.path().to_path_buf();
        assert!(MrrSync::start(cap, BASE.into(), every, Some(dir_path), None).is_err());
    }

    #[tokio::test]
    async fn env_then_gui_override_then_disconnect_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mrr.json");
        let cap = Arc::new(CapacityBook::new());
        let every = Duration::from_secs(3600);
        let s = MrrSync::start(
            cap.clone(),
            BASE.into(),
            every,
            Some(path.clone()),
            Some(creds("env-key-AAAA")),
        )
        .unwrap();
        let st = s.status();
        assert!(st.connected);
        assert_eq!(st.source, Some(Source::Env));
        assert_eq!(st.key_hint.as_deref(), Some("…AAAA"));
        assert_eq!(st.rental_ids, vec!["12".to_string()]);
        assert!(cap.snapshot(0).mrr_enabled);

        s.set(Some(creds("gui-key-BBBB"))).unwrap();
        assert_eq!(s.status().source, Some(Source::Gui));
        assert_eq!(s.status().key_hint.as_deref(), Some("…BBBB"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // The secret is saved but never in the status.
        assert!(!serde_json::to_string(&s.status())
            .unwrap()
            .contains("s3cret"));
        drop(s);

        // Restart: the saved key wins over the env.
        let s = MrrSync::start(
            cap.clone(),
            BASE.into(),
            every,
            Some(path.clone()),
            Some(creds("env-key-AAAA")),
        )
        .unwrap();
        assert_eq!(s.status().key_hint.as_deref(), Some("…BBBB"));

        // Disconnect: stays off across a restart even with env set.
        s.set(None).unwrap();
        assert!(!s.status().connected);
        assert!(!cap.snapshot(0).mrr_enabled);
        drop(s);
        let s = MrrSync::start(
            cap,
            BASE.into(),
            every,
            Some(path),
            Some(creds("env-key-AAAA")),
        )
        .unwrap();
        assert!(!s.status().connected);
    }

    #[test]
    fn blank_credentials_are_none() {
        assert!(MrrCredentials::new(" ", "x", &[]).is_none());
        assert!(MrrCredentials::new("k", "", &[]).is_none());
        assert!(!format!("{:?}", creds("abcdWXYZ")).contains("s3cret"));
    }
}
