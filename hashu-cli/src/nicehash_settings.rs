//! The operator's NiceHash API key, set in the operator GUI or app.
//!
//! The mine will buy hashrate on NiceHash with it; for now it checks the
//! key and reads the balance there. Credentials come from
//! `NICEHASH_API_KEY` / `NICEHASH_API_SECRET` / `NICEHASH_ORG_ID` at
//! start, or from the operator GUI, which saves them to `nicehash.json`
//! in the data dir (mode 0600). As with MRR (`crate::mrr_sync`), a saved
//! choice wins over the env, a saved "cleared" included: delete
//! `nicehash.json` to go back to the env. The secret is never shown again:
//! the status carries the key's last 4 characters and the organization id.

use std::path::PathBuf;
use std::sync::Mutex;

use hashu_mint::nicehash::{Balance, NiceHashAccount};
use serde::{Deserialize, Serialize};

/// The currency the balance check reads.
const CURRENCY: &str = "BTC";

/// A NiceHash API key, its secret and the organization it belongs to.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct NiceHashCredentials {
    pub key: String,
    pub secret: String,
    pub org_id: String,
}

impl std::fmt::Debug for NiceHashCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NiceHashCredentials")
            .field("key", &key_hint(&self.key))
            .field("org_id", &self.org_id)
            .finish_non_exhaustive()
    }
}

impl NiceHashCredentials {
    /// Trimmed, or `None` when any of the three is blank.
    pub fn new(key: &str, secret: &str, org_id: &str) -> Option<Self> {
        let (key, secret, org_id) = (key.trim(), secret.trim(), org_id.trim());
        if key.is_empty() || secret.is_empty() || org_id.is_empty() {
            return None;
        }
        Some(Self {
            key: key.into(),
            secret: secret.into(),
            org_id: org_id.into(),
        })
    }
}

/// What `nicehash.json` holds: the operator's choice, `None` = cleared.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    credentials: Option<NiceHashCredentials>,
}

/// Where the running credentials came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Env,
    Gui,
}

/// The last balance check.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Check {
    pub at_ms: u64,
    /// `None` when the check failed.
    pub balance: Option<Balance>,
    pub error: Option<String>,
}

/// What the GUI shows. Never the secret, and only the key's last 4.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NiceHashStatus {
    pub connected: bool,
    pub source: Option<Source>,
    pub key_hint: Option<String>,
    pub org_id: Option<String>,
    pub last_check: Option<Check>,
}

struct Current {
    creds: Option<NiceHashCredentials>,
    source: Option<Source>,
    last_check: Option<Check>,
}

pub struct NiceHashSettings {
    base: String,
    path: Option<PathBuf>,
    cur: Mutex<Current>,
}

impl std::fmt::Debug for NiceHashSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NiceHashSettings")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

fn key_hint(key: &str) -> String {
    let tail: Vec<char> = key.chars().rev().take(4).collect();
    format!("…{}", tail.into_iter().rev().collect::<String>())
}

fn now_ms() -> u64 {
    hashu_mint::capacity::now_ms()
}

impl NiceHashSettings {
    /// The saved choice if `path` holds one, else `env`.
    pub fn load(
        base: String,
        path: Option<PathBuf>,
        env: Option<NiceHashCredentials>,
    ) -> anyhow::Result<Self> {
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
                        "NiceHash credentials saved in the operator GUI override NICEHASH_API_KEY"
                    );
                }
                (s.credentials, Source::Gui)
            }
            None => (env, Source::Env),
        };
        Ok(Self {
            base,
            path,
            cur: Mutex::new(Current {
                source: creds.as_ref().map(|_| source),
                creds,
                last_check: None,
            }),
        })
    }

    pub fn status(&self) -> NiceHashStatus {
        let c = self.cur.lock().unwrap();
        NiceHashStatus {
            connected: c.creds.is_some(),
            source: c.creds.as_ref().and(c.source),
            key_hint: c.creds.as_ref().map(|c| key_hint(&c.key)),
            org_id: c.creds.as_ref().map(|c| c.org_id.clone()),
            last_check: c.last_check.clone(),
        }
    }

    /// The running credentials, secret included (server side only).
    pub fn current(&self) -> Option<NiceHashCredentials> {
        self.cur.lock().unwrap().creds.clone()
    }

    /// A client for `creds`.
    pub fn account(&self, creds: &NiceHashCredentials) -> NiceHashAccount {
        NiceHashAccount::with_base(
            self.base.clone(),
            creds.key.clone(),
            creds.secret.clone(),
            creds.org_id.clone(),
        )
    }

    /// Check `creds` with NiceHash (reads the BTC balance) and, if they
    /// work, save them over the running ones.
    pub async fn connect(&self, creds: NiceHashCredentials) -> Result<NiceHashStatus, String> {
        let balance = self
            .account(&creds)
            .balance(CURRENCY)
            .await
            .map_err(|e| format!("NiceHash rejected these credentials: {e}"))?;
        self.save(&Saved {
            credentials: Some(creds.clone()),
        })
        .map_err(|e| e.to_string())?;
        let mut c = self.cur.lock().unwrap();
        tracing::info!(key = %key_hint(&creds.key), org_id = %creds.org_id, "operator set NiceHash credentials");
        c.creds = Some(creds);
        c.source = Some(Source::Gui);
        c.last_check = Some(Check {
            at_ms: now_ms(),
            balance: Some(balance),
            error: None,
        });
        drop(c);
        Ok(self.status())
    }

    /// Forget the running credentials, and keep them forgotten across a
    /// restart even with the env set.
    pub fn clear(&self) -> anyhow::Result<NiceHashStatus> {
        self.save(&Saved { credentials: None })?;
        let mut c = self.cur.lock().unwrap();
        c.creds = None;
        c.source = None;
        c.last_check = None;
        drop(c);
        tracing::info!("operator cleared NiceHash credentials");
        Ok(self.status())
    }

    /// Read the balance again with the running credentials.
    pub async fn check(&self) -> Result<NiceHashStatus, String> {
        let creds = self.current().ok_or("no NiceHash API key set")?;
        let result = self.account(&creds).balance(CURRENCY).await;
        let check = match result {
            Ok(b) => Check {
                at_ms: now_ms(),
                balance: Some(b),
                error: None,
            },
            Err(e) => Check {
                at_ms: now_ms(),
                balance: None,
                error: Some(e.to_string()),
            },
        };
        let mut c = self.cur.lock().unwrap();
        // Unless the key changed meanwhile.
        if c.creds.as_ref() == Some(&creds) {
            c.last_check = Some(check);
        }
        drop(c);
        Ok(self.status())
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn creds(key: &str) -> NiceHashCredentials {
        NiceHashCredentials::new(key, " s3cret ", "org-1").unwrap()
    }

    async fn nicehash(ok: bool) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v2/time"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "serverTime": 1_700_000_000_000u64 })),
            )
            .mount(&server)
            .await;
        let answer = if ok {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "currency": "BTC", "available": "0.001", "totalBalance": "0.002"
            }))
        } else {
            ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "errors": [{ "message": "Invalid key" }]
            }))
        };
        Mock::given(method("GET"))
            .and(path("/main/api/v2/accounting/account2/BTC"))
            .respond_with(answer)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn env_then_gui_then_clear_persists_and_never_shows_the_secret() {
        let server = nicehash(true).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nicehash.json");
        let s = NiceHashSettings::load(server.uri(), Some(file.clone()), Some(creds("env-AAAA")))
            .unwrap();
        let st = s.status();
        assert!(st.connected);
        assert_eq!(st.source, Some(Source::Env));
        assert_eq!(st.key_hint.as_deref(), Some("…AAAA"));
        assert_eq!(st.org_id.as_deref(), Some("org-1"));
        assert!(st.last_check.is_none());

        let st = s.connect(creds("gui-BBBB")).await.unwrap();
        assert_eq!(st.source, Some(Source::Gui));
        assert_eq!(st.key_hint.as_deref(), Some("…BBBB"));
        let check = st.last_check.unwrap();
        assert_eq!(check.balance.unwrap().available, 0.001);
        assert!(check.error.is_none());
        assert!(!serde_json::to_string(&s.status())
            .unwrap()
            .contains("s3cret"));
        assert!(!format!("{s:?}").contains("s3cret"));
        assert_eq!(s.current().unwrap().secret, "s3cret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Restart: the saved key wins over the env.
        let s = NiceHashSettings::load(server.uri(), Some(file.clone()), Some(creds("env-AAAA")))
            .unwrap();
        assert_eq!(s.status().key_hint.as_deref(), Some("…BBBB"));
        assert!(s
            .check()
            .await
            .unwrap()
            .last_check
            .unwrap()
            .balance
            .is_some());

        // Cleared: stays cleared across a restart even with env set.
        assert!(!s.clear().unwrap().connected);
        assert!(s.check().await.is_err());
        let s = NiceHashSettings::load(server.uri(), Some(file), Some(creds("env-AAAA"))).unwrap();
        assert!(!s.status().connected);
        assert_eq!(s.status().source, None);
    }

    #[tokio::test]
    async fn refused_keys_are_not_saved_and_failed_checks_are_kept() {
        let bad = nicehash(false).await;
        let s = NiceHashSettings::load(bad.uri(), None, None).unwrap();
        assert!(!s.status().connected);
        let e = s.connect(creds("bad-CCCC")).await.unwrap_err();
        assert!(e.contains("Invalid key"), "{e}");
        assert!(!s.status().connected);

        // A key that worked, then NiceHash refuses it.
        let s = NiceHashSettings::load(bad.uri(), None, Some(creds("env-DDDD"))).unwrap();
        let check = s.check().await.unwrap().last_check.unwrap();
        assert!(check.balance.is_none());
        assert!(check.error.unwrap().contains("401"));
    }

    #[test]
    fn unreadable_saved_settings_are_an_error_and_blanks_are_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nicehash.json");
        std::fs::write(&file, "not json").unwrap();
        assert!(NiceHashSettings::load("http://x".into(), Some(file), None).is_err());
        let as_dir = Some(dir.path().to_path_buf());
        assert!(NiceHashSettings::load("http://x".into(), as_dir, None).is_err());
        // Saving into a folder that does not exist fails.
        let s = NiceHashSettings::load(
            "http://x".into(),
            Some(dir.path().join("no/such/nicehash.json")),
            None,
        )
        .unwrap();
        assert!(s.clear().is_err());

        assert!(NiceHashCredentials::new("k", "s", " ").is_none());
        assert!(NiceHashCredentials::new("", "s", "o").is_none());
        assert!(NiceHashCredentials::new("k", "", "o").is_none());
        assert!(!format!("{:?}", creds("abcdWXYZ")).contains("s3cret"));
    }
}
