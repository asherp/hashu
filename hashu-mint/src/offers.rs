//! Shared mine offers: each miner's ask, and how much they may sell.
//!
//! In a shared mine many small miners sell through one mine and are paid
//! per hash delivered. Each miner offers TiH at their own ask
//! (`ask_sats_per_eih`, like a supplier mine's), optionally up to an
//! amount they choose (`max_tih`).
//!
//! What a miner may sell is capped by the horizon rule the mine's own
//! stock follows ([`crate::stock`]): their average hashrate (EWMA,
//! half-life horizon / 2) × the horizon, minus what they sold and have not
//! delivered yet. Each delivery frees room to sell more.
//!
//! [`OfferBook::walk`] fills an amount from the cheapest ask up, as a
//! market order on an order book does (ties: the offer set first), and
//! prices it at each fill's ask. The buyer sees one total; the miners'
//! asks stay inside the mine.
//!
//! Offers and each miner's average are kept in the shared mine's own
//! SQLite database (`shared-mine.sqlite`), apart from CDK's.

use std::path::Path;
use std::sync::Mutex;

use hashu_core::denom::{msat_for_tih_at_sats_per_eih, tih_from_ths_hours};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::stock::{half_life_hours, Ewma};

/// Longest miner name kept (registry names are at most 32 characters).
pub const MAX_MINER_LEN: usize = 64;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS offers (
    miner TEXT PRIMARY KEY,
    ask_sats_per_eih INTEGER NOT NULL,
    max_tih INTEGER,
    set_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS miner_hashrate (
    miner TEXT PRIMARY KEY,
    ewma_ths REAL NOT NULL,
    at_ms INTEGER NOT NULL
);
";

/// One miner's offer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Offer {
    pub miner: String,
    /// Whole sats per EiH (2^60 hashes).
    pub ask_sats_per_eih: u64,
    /// The most TiH the miner wants to sell; `None`: as much as the cap
    /// allows.
    pub max_tih: Option<u64>,
    /// When the offer was set, ms since the Unix epoch.
    pub set_ms: u64,
}

/// An offer with what it can sell now.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OfferView {
    #[serde(flatten)]
    pub offer: Offer,
    /// The miner's average hashrate, TH/s.
    pub average_ths: f64,
    /// Average × horizon, in TiH, before owed hashes come off.
    pub cap_tih: u64,
    /// Sold and not yet delivered.
    pub owed_tih: u64,
    /// What it can sell now: `min(max_tih, cap − owed)`.
    pub available_tih: u64,
}

/// Part of an amount filled from one offer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Fill {
    pub miner: String,
    pub tih: u64,
    pub ask_sats_per_eih: u64,
    /// `tih` at the ask, rounded up to the millisat.
    pub msat: u64,
}

/// What [`OfferBook::walk`] found for an amount.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Walk {
    pub amount_tih: u64,
    pub fills: Vec<Fill>,
    /// Sum of the fills: what the miners get.
    pub msat: u64,
}

/// Why an offer was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OfferError {
    #[error("ask must be at least 1 sat per EiH")]
    ZeroAsk,
    #[error("max_tih must be at least 1 TiH when given")]
    ZeroMax,
    #[error("miner name must be 1 to {MAX_MINER_LEN} characters")]
    BadMiner,
    #[error("offer database: {0}")]
    Db(String),
}

impl From<rusqlite::Error> for OfferError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e.to_string())
    }
}

/// The shared mine's offers. Cheap to call from async code: every call is
/// a short query under one lock.
#[derive(Debug)]
pub struct OfferBook {
    db: Mutex<Connection>,
}

fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn to_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

impl OfferBook {
    /// Open (creating if missing) the database at `path`.
    pub fn open(path: &Path) -> Result<Self, OfferError> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| OfferError::Db(e.to_string()))?;
        }
        let db = Connection::open(path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        Self::with(db)
    }

    /// An in-memory book, for tests.
    pub fn in_memory() -> Result<Self, OfferError> {
        Self::with(Connection::open_in_memory()?)
    }

    fn with(db: Connection) -> Result<Self, OfferError> {
        db.execute_batch(SCHEMA)?;
        Ok(Self { db: Mutex::new(db) })
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Set (or replace) `miner`'s offer at `now_ms`.
    pub fn set(
        &self,
        miner: &str,
        ask_sats_per_eih: u64,
        max_tih: Option<u64>,
        now_ms: u64,
    ) -> Result<Offer, OfferError> {
        if miner.is_empty() || miner.chars().count() > MAX_MINER_LEN {
            return Err(OfferError::BadMiner);
        }
        if ask_sats_per_eih == 0 {
            return Err(OfferError::ZeroAsk);
        }
        if max_tih == Some(0) {
            return Err(OfferError::ZeroMax);
        }
        self.db().execute(
            "INSERT INTO offers (miner, ask_sats_per_eih, max_tih, set_ms) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(miner) DO UPDATE SET ask_sats_per_eih = ?2, max_tih = ?3, set_ms = ?4",
            params![
                miner,
                to_i64(ask_sats_per_eih),
                max_tih.map(to_i64),
                to_i64(now_ms)
            ],
        )?;
        Ok(Offer {
            miner: miner.to_string(),
            ask_sats_per_eih,
            max_tih,
            set_ms: now_ms,
        })
    }

    /// Withdraw `miner`'s offer. Whether there was one.
    pub fn remove(&self, miner: &str) -> Result<bool, OfferError> {
        Ok(self
            .db()
            .execute("DELETE FROM offers WHERE miner = ?1", params![miner])?
            > 0)
    }

    /// `miner`'s offer, if any.
    pub fn get(&self, miner: &str) -> Result<Option<Offer>, OfferError> {
        Ok(self
            .db()
            .query_row(
                "SELECT miner, ask_sats_per_eih, max_tih, set_ms FROM offers WHERE miner = ?1",
                params![miner],
                row_offer,
            )
            .optional()?)
    }

    /// Every offer, cheapest ask first (ties: set first).
    pub fn offers(&self) -> Result<Vec<Offer>, OfferError> {
        let db = self.db();
        let mut q = db.prepare(
            "SELECT miner, ask_sats_per_eih, max_tih, set_ms FROM offers
             ORDER BY ask_sats_per_eih, set_ms, miner",
        )?;
        let rows = q.query_map([], row_offer)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Fold in each miner's measured hashrate (`(name, TH/s)`) at
    /// `now_ms`. Miners with an offer but no sample read as 0 TH/s, so a
    /// miner whose rigs are gone stops selling as the average falls.
    pub fn observe(
        &self,
        rates_ths: &[(String, f64)],
        horizon_hours: f64,
        now_ms: u64,
    ) -> Result<(), OfferError> {
        let half_life = half_life_hours(horizon_hours);
        let mut db = self.db();
        let tx = db.transaction()?;
        let mut names: Vec<String> = {
            let mut q = tx.prepare("SELECT miner FROM offers")?;
            let rows = q.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<_, _>>()?
        };
        for (n, _) in rates_ths {
            if !names.contains(n) {
                names.push(n.clone());
            }
        }
        for name in names {
            let ths = rates_ths
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, t)| *t)
                .unwrap_or(0.0);
            let mut e = load_ewma(&tx, &name)?;
            e.observe(ths, half_life, now_ms);
            tx.execute(
                "INSERT INTO miner_hashrate (miner, ewma_ths, at_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(miner) DO UPDATE SET ewma_ths = ?2, at_ms = ?3",
                params![name, e.ths(), to_i64(e.at_ms)],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// `miner`'s average hashrate, TH/s (0 before any sample).
    pub fn average_ths(&self, miner: &str) -> Result<f64, OfferError> {
        Ok(load_ewma(&self.db(), miner)?.ths())
    }

    /// Every offer with what it can sell now, cheapest first. `owed_tih`
    /// says what each miner has sold and not delivered.
    pub fn views(
        &self,
        horizon_hours: f64,
        owed_tih: impl Fn(&str) -> u64,
    ) -> Result<Vec<OfferView>, OfferError> {
        let offers = self.offers()?;
        let db = self.db();
        offers
            .into_iter()
            .map(|offer| {
                let average_ths = load_ewma(&db, &offer.miner)?.ths();
                let cap = tih_from_ths_hours(average_ths, horizon_hours.max(0.0));
                let cap_tih = if cap.is_finite() && cap > 0.0 {
                    cap.floor().min(u64::MAX as f64) as u64
                } else {
                    0
                };
                let owed = owed_tih(&offer.miner);
                let room = cap_tih.saturating_sub(owed);
                let available_tih = offer.max_tih.map_or(room, |m| m.min(room));
                Ok(OfferView {
                    offer,
                    average_ths,
                    cap_tih,
                    owed_tih: owed,
                    available_tih,
                })
            })
            .collect()
    }

    /// Fill `amount_tih` from the cheapest ask up. `None` when the offers
    /// can't cover it (or a price overflows).
    pub fn walk(views: &[OfferView], amount_tih: u64) -> Option<Walk> {
        let mut sorted: Vec<&OfferView> = views.iter().filter(|v| v.available_tih > 0).collect();
        sorted.sort_by(|a, b| {
            (a.offer.ask_sats_per_eih, a.offer.set_ms, &a.offer.miner).cmp(&(
                b.offer.ask_sats_per_eih,
                b.offer.set_ms,
                &b.offer.miner,
            ))
        });
        let mut left = amount_tih;
        let mut fills = Vec::new();
        let mut msat: u64 = 0;
        for v in sorted {
            if left == 0 {
                break;
            }
            let tih = left.min(v.available_tih);
            let m = msat_for_tih_at_sats_per_eih(tih, v.offer.ask_sats_per_eih)?;
            msat = msat.checked_add(m)?;
            fills.push(Fill {
                miner: v.offer.miner.clone(),
                tih,
                ask_sats_per_eih: v.offer.ask_sats_per_eih,
                msat: m,
            });
            left -= tih;
        }
        (left == 0 && amount_tih > 0).then_some(Walk {
            amount_tih,
            fills,
            msat,
        })
    }
}

fn row_offer(r: &rusqlite::Row<'_>) -> rusqlite::Result<Offer> {
    Ok(Offer {
        miner: r.get(0)?,
        ask_sats_per_eih: to_u64(r.get(1)?),
        max_tih: r.get::<_, Option<i64>>(2)?.map(to_u64),
        set_ms: to_u64(r.get(3)?),
    })
}

fn load_ewma(db: &Connection, miner: &str) -> Result<Ewma, OfferError> {
    Ok(db
        .query_row(
            "SELECT ewma_ths, at_ms FROM miner_hashrate WHERE miner = ?1",
            params![miner],
            |r| {
                Ok(Ewma {
                    ths: Some(r.get(0)?),
                    at_ms: to_u64(r.get(1)?),
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashu_core::denom::TIH_PER_EIH;

    const HOUR_MS: u64 = 3_600_000;

    #[test]
    fn offers_are_set_replaced_listed_and_removed() {
        let b = OfferBook::in_memory().unwrap();
        assert!(b.offers().unwrap().is_empty());
        b.set("bob", 700, None, 1).unwrap();
        b.set("alice", 600, Some(5_000), 2).unwrap();
        b.set("carol", 600, None, 3).unwrap();
        let names: Vec<_> = b.offers().unwrap().into_iter().map(|o| o.miner).collect();
        // Cheapest first; ties by who set first.
        assert_eq!(names, ["alice", "carol", "bob"]);
        // Replacing moves it to the back of its price.
        b.set("alice", 600, Some(6_000), 4).unwrap();
        assert_eq!(b.offers().unwrap()[0].miner, "carol");
        assert_eq!(b.get("alice").unwrap().unwrap().max_tih, Some(6_000));
        assert!(b.remove("alice").unwrap());
        assert!(!b.remove("alice").unwrap());
        assert_eq!(b.get("alice").unwrap(), None);
    }

    #[test]
    fn bad_offers_are_refused() {
        let b = OfferBook::in_memory().unwrap();
        assert_eq!(b.set("a", 0, None, 1), Err(OfferError::ZeroAsk));
        assert_eq!(b.set("a", 1, Some(0), 1), Err(OfferError::ZeroMax));
        assert_eq!(b.set("", 1, None, 1), Err(OfferError::BadMiner));
        let long = "x".repeat(MAX_MINER_LEN + 1);
        assert_eq!(b.set(&long, 1, None, 1), Err(OfferError::BadMiner));
        assert!(b.offers().unwrap().is_empty());
        assert!(OfferError::from(rusqlite::Error::InvalidQuery)
            .to_string()
            .starts_with("offer database"));
    }

    #[test]
    fn cap_is_average_hashrate_times_horizon_minus_owed() {
        let b = OfferBook::in_memory().unwrap();
        b.set("alice", 600, None, 1).unwrap();
        b.set("bob", 600, Some(100), 2).unwrap();
        b.set("idle", 600, None, 3).unwrap();
        // No samples yet: nothing to sell.
        let v = b.views(24.0, |_| 0).unwrap();
        assert!(v.iter().all(|v| v.available_tih == 0));

        b.observe(&[("alice".into(), 1.0), ("bob".into(), 1.0)], 24.0, HOUR_MS)
            .unwrap();
        assert_eq!(b.average_ths("alice").unwrap(), 1.0);
        let v = b
            .views(24.0, |m| if m == "alice" { 1_000 } else { 0 })
            .unwrap();
        let alice = v.iter().find(|v| v.offer.miner == "alice").unwrap();
        let cap = tih_from_ths_hours(1.0, 24.0).floor() as u64;
        assert_eq!(alice.cap_tih, cap);
        assert_eq!(alice.owed_tih, 1_000);
        assert_eq!(alice.available_tih, cap - 1_000);
        // Bob caps himself.
        let bob = v.iter().find(|v| v.offer.miner == "bob").unwrap();
        assert_eq!(bob.available_tih, 100);
        // Owing more than the cap leaves nothing, never less.
        let v = b.views(24.0, |_| u64::MAX).unwrap();
        assert!(v.iter().all(|v| v.available_tih == 0));
        // A bad horizon sells nothing.
        let v = b.views(f64::NAN, |_| 0).unwrap();
        assert!(v.iter().all(|v| v.cap_tih == 0));
    }

    #[test]
    fn a_miner_whose_rigs_leave_stops_selling_as_the_average_falls() {
        let b = OfferBook::in_memory().unwrap();
        b.set("alice", 600, None, 1).unwrap();
        b.observe(&[("alice".into(), 2.0)], 2.0, 0).unwrap();
        // One half-life (horizon / 2 = 1 h) with no rigs halves it.
        b.observe(&[], 2.0, HOUR_MS).unwrap();
        assert!((b.average_ths("alice").unwrap() - 1.0).abs() < 1e-9);
        // A miner sampled without an offer is kept too.
        b.observe(&[("bob".into(), 3.0)], 2.0, HOUR_MS).unwrap();
        assert_eq!(b.average_ths("bob").unwrap(), 3.0);
        assert_eq!(b.average_ths("nobody").unwrap(), 0.0);
    }

    #[test]
    fn walk_fills_from_the_cheapest_ask_up() {
        let view = |m: &str, ask, avail, set_ms| OfferView {
            offer: Offer {
                miner: m.into(),
                ask_sats_per_eih: ask,
                max_tih: None,
                set_ms,
            },
            average_ths: 0.0,
            cap_tih: avail,
            owed_tih: 0,
            available_tih: avail,
        };
        let eih = TIH_PER_EIH;
        let views = vec![
            view("dear", 700, eih, 1),
            view("cheap", 500, eih / 2, 2),
            view("tied", 500, eih, 3),
            view("empty", 100, 0, 0),
        ];
        let w = OfferBook::walk(&views, eih).unwrap();
        let got: Vec<_> = w.fills.iter().map(|f| (f.miner.as_str(), f.tih)).collect();
        assert_eq!(got, [("cheap", eih / 2), ("tied", eih / 2)]);
        assert_eq!(w.msat, 500_000);
        // Past the cheap ones it walks up to the dear one.
        let w = OfferBook::walk(&views, 2 * eih).unwrap();
        assert_eq!(w.fills.len(), 3);
        assert_eq!(w.msat, 500_000 + 250_000 + 350_000);
        // More than everyone has, or nothing at all: no fill.
        assert_eq!(OfferBook::walk(&views, 3 * eih), None);
        assert_eq!(OfferBook::walk(&views, 0), None);
        assert_eq!(OfferBook::walk(&[], 1), None);
        // A price that overflows is no fill.
        assert_eq!(
            OfferBook::walk(&[view("big", u64::MAX, u64::MAX, 0)], u64::MAX),
            None
        );
    }

    #[test]
    fn offers_and_averages_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("shared-mine.sqlite");
        {
            let b = OfferBook::open(&path).unwrap();
            b.set("alice", 600, Some(9), 7).unwrap();
            b.observe(&[("alice".into(), 1.5)], 24.0, 1).unwrap();
        }
        let b = OfferBook::open(&path).unwrap();
        assert_eq!(b.get("alice").unwrap().unwrap().set_ms, 7);
        assert_eq!(b.average_ths("alice").unwrap(), 1.5);
        // A directory where the file should be.
        assert!(OfferBook::open(dir.path()).is_err());
    }
}
