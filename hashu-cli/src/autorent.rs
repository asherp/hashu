//! Dry run of automatic MiningRigRentals renting (see `hashu_mint::autorent`).
//!
//! Every few minutes, while the operator has it on, it reads MRR's public
//! rig listing, the redeemed work still waiting and the mine's sale price,
//! and logs what it would rent. It never rents: this module holds no MRR
//! key and makes no authenticated call. Settings and the virtual rentals are
//! saved to `autorent.json` in the data dir.
//!
//! Each would-be rental gets a worker name of a random Glossia spell verb
//! then noun, e.g. `mrr-accio-lumos` (`crate::rig_names`).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hashu_mint::autorent::{self, Entry, ListedRig, Outcome, Settings, State};
use hashu_mint::capacity::now_ms;
use hashu_mint::oracle::mrr::MrrClient;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// How often the dry run plans.
pub const EVERY: Duration = Duration::from_secs(300);
/// Listing pages read per pass (100 rigs each).
const PAGES: usize = 3;
/// Log entries the status shows.
const SHOWN: usize = 60;

/// A spell name not in `taken`, e.g. `mrr-accio-lumos` (`crate::rig_names`).
pub fn worker_name(taken: &HashSet<String>) -> String {
    crate::rig_names::pick("mrr", taken)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    settings: Settings,
    #[serde(default)]
    state: State,
}

#[derive(Debug, Default)]
struct Inner {
    saved: Saved,
    /// Rigs and time of the last listing read.
    listing: Option<(u64, usize)>,
    error: Option<String>,
}

pub struct AutoRent {
    path: Option<PathBuf>,
    client: MrrClient,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for AutoRent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutoRent").finish_non_exhaustive()
    }
}

impl AutoRent {
    /// Load `path` (missing = defaults: off). `client` reads the listing.
    pub fn load(path: Option<PathBuf>, client: MrrClient) -> anyhow::Result<Self> {
        let saved = match &path {
            Some(p) if p.exists() => {
                let text = std::fs::read_to_string(p)?;
                serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?
            }
            _ => Saved::default(),
        };
        Ok(Self {
            path,
            client,
            inner: Mutex::new(Inner {
                saved,
                ..Inner::default()
            }),
        })
    }

    pub fn settings(&self) -> Settings {
        self.inner.lock().unwrap().saved.settings.clone()
    }

    fn save(&self, saved: &Saved) -> anyhow::Result<()> {
        let Some(p) = &self.path else { return Ok(()) };
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(saved)?)?;
        std::fs::rename(&tmp, p)?;
        Ok(())
    }

    /// Change settings from a JSON object of the fields to change. Turning
    /// the dry run off forgets its schedule and virtual rentals.
    pub fn set(&self, patch: &Value) -> Result<Value, String> {
        let Some(patch) = patch.as_object() else {
            return Err("expected a JSON object".into());
        };
        let mut g = self.inner.lock().unwrap();
        let mut v = serde_json::to_value(&g.saved.settings).map_err(|e| e.to_string())?;
        for (k, x) in patch {
            if v.get(k).is_none() {
                return Err(format!("unknown setting {k}"));
            }
            v[k] = x.clone();
        }
        let new: Settings = serde_json::from_value(v).map_err(|e| e.to_string())?;
        new.validate()?;
        if g.saved.settings.on && !new.on {
            g.saved.state.reset();
        }
        g.saved.settings = new;
        self.save(&g.saved).map_err(|e| e.to_string())?;
        drop(g);
        Ok(self.status(now_ms()))
    }

    /// One pass with what the caller read. Returns the new log entries.
    pub fn tick(&self, now: u64, inp: &autorent::Inputs, listing: &[ListedRig]) -> Vec<Entry> {
        let mut g = self.inner.lock().unwrap();
        if !g.saved.settings.on {
            return Vec::new();
        }
        let s = g.saved.settings.clone();
        let mut namer = worker_name;
        let out = autorent::step(&s, &mut g.saved.state, now, inp, listing, &mut namer);
        g.listing = Some((now, listing.len()));
        g.error = None;
        if let Err(e) = self.save(&g.saved) {
            tracing::warn!(error = %e, "could not save autorent.json");
        }
        for e in &out {
            match &e.outcome {
                Outcome::WouldRent(r) => tracing::info!(
                    rig = r.rig_id, ths = r.ths, hours = r.hours, sats = r.cost_sats,
                    worker = %r.worker, "dry run: would rent"
                ),
                Outcome::Stopped { stop, .. } => {
                    tracing::info!(?stop, "dry run: a limit stopped a rental")
                }
            }
        }
        out
    }

    fn failed(&self, e: String) {
        self.inner.lock().unwrap().error = Some(e);
    }

    /// What the operator page shows.
    pub fn status(&self, now: u64) -> Value {
        let g = self.inner.lock().unwrap();
        let (s, st) = (&g.saved.settings, &g.saved.state);
        let running: Vec<_> = st.running(now).cloned().collect();
        let planned: Vec<_> = st
            .rentals
            .iter()
            .filter(|r| r.start_ms > now)
            .cloned()
            .collect();
        let day = now.saturating_sub(24 * 3_600_000);
        let stopped_24h = st
            .log
            .iter()
            .filter(|e| e.at_ms > day && matches!(e.outcome, Outcome::Stopped { .. }))
            .count();
        let log: Vec<&Entry> = st.log.iter().rev().take(SHOWN).collect();
        json!({
            "settings": s,
            "now_ms": now,
            "running": running,
            "planned": planned,
            "running_ths": running.iter().map(|r| r.ths).sum::<f64>(),
            "spent_24h_sats": st.spent_24h(now),
            "stopped_24h": stopped_24h,
            "last_check": st.last_check,
            "next_check_ms": st.next_check_ms(s),
            "listing": g.listing.map(|(at, n)| json!({ "at_ms": at, "rigs": n })),
            "error": g.error,
            "log": log,
        })
    }

    /// Read the listing, then [`Self::tick`]. `read` gives the mine's side.
    pub async fn pass(&self, inp: autorent::Inputs) {
        let s = self.settings();
        if !s.on {
            return;
        }
        let max_min = s.lane_hours.max(s.finish_within_hours).floor() as u32;
        match self.client.fetch_listing(max_min, PAGES).await {
            Ok(listing) => {
                self.tick(now_ms(), &inp, &listing);
            }
            Err(e) => {
                tracing::warn!(error = %e, "dry run: could not read the MRR listing");
                self.failed(format!("MRR listing: {e}"));
            }
        }
    }
}

/// Plan every [`EVERY`] while on. `inputs` reads backlog, hashrate and price.
pub async fn run<F, Fut>(a: Arc<AutoRent>, inputs: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<autorent::Inputs>>,
{
    let mut tick = tokio::time::interval(EVERY);
    loop {
        tick.tick().await;
        if !a.settings().on {
            continue;
        }
        match inputs().await {
            Ok(inp) => a.pass(inp).await,
            Err(e) => a.failed(format!("mine: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashu_mint::autorent::Inputs;

    fn rig(id: u64, ths: f64, price: f64) -> ListedRig {
        ListedRig {
            id,
            ths,
            sats_per_th_day: price,
            min_hours: 3.0,
            max_hours: 24.0,
            rpi: Some(99.0),
        }
    }

    #[test]
    fn names_are_spells_and_unique() {
        let mut taken = HashSet::new();
        for _ in 0..200 {
            let n = worker_name(&taken);
            assert!(n.starts_with("mrr-"), "{n}");
            assert!(taken.insert(n));
        }
    }

    #[test]
    fn off_by_default_and_ticks_do_nothing() {
        let a = AutoRent::load(None, MrrClient::new()).unwrap();
        assert!(!a.settings().on);
        assert!(a
            .tick(1, &Inputs::default(), &[rig(1, 32.0, 60.0)])
            .is_empty());
        let s = a.status(1);
        assert_eq!(s["settings"]["on"], false);
        assert_eq!(s["settings"]["max_sats_per_day"], 15_000);
        assert_eq!(s["log"], json!([]));
    }

    #[test]
    fn set_validates_saves_and_turning_off_resets() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("autorent.json");
        let a = AutoRent::load(Some(p.clone()), MrrClient::new()).unwrap();
        assert!(a.set(&json!({ "lanes": 0 })).unwrap_err().contains("lanes"));
        assert!(a
            .set(&json!({ "nope": 1 }))
            .unwrap_err()
            .contains("unknown"));
        assert!(a.set(&json!([1])).is_err());
        assert!(a.set(&json!({ "lanes": "x" })).is_err());
        a.set(&json!({ "on": true, "base_ths": 64.0 })).unwrap();
        let e = a.tick(
            0,
            &Inputs::default(),
            &[rig(1, 32.0, 60.0), rig(2, 20.0, 70.0)],
        );
        assert_eq!(e.len(), 1);
        let s = a.status(1);
        assert_eq!(s["running"].as_array().unwrap().len(), 1);
        assert!(s["running"][0]["worker"]
            .as_str()
            .unwrap()
            .starts_with("mrr-"));
        assert!(s["spent_24h_sats"].as_u64().unwrap() > 0);
        assert_eq!(s["listing"]["rigs"], 2);
        // Saved and read back.
        let b = AutoRent::load(Some(p.clone()), MrrClient::new()).unwrap();
        assert_eq!(b.status(1)["running"], s["running"]);
        assert_eq!(b.settings().base_ths, 64.0);
        // Off forgets virtual rentals but keeps the log.
        let s = a.set(&json!({ "on": false })).unwrap();
        assert_eq!(s["running"], json!([]));
        assert_eq!(s["log"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn unreadable_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("autorent.json");
        std::fs::write(&p, "{not json").unwrap();
        assert!(AutoRent::load(Some(p), MrrClient::new()).is_err());
    }

    #[tokio::test]
    async fn a_failed_listing_read_shows_as_an_error() {
        let a = AutoRent::load(
            None,
            MrrClient::with_base("http://127.0.0.1:9".into(), "sha256ab".into()),
        )
        .unwrap();
        // Off: no read at all.
        a.pass(Inputs::default()).await;
        assert_eq!(a.status(0)["error"], Value::Null);
        a.set(&json!({ "on": true })).unwrap();
        a.pass(Inputs::default()).await;
        assert!(a.status(0)["error"]
            .as_str()
            .unwrap()
            .starts_with("MRR listing"));
    }
}
