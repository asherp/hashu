//! Per-connection Stratum V1 state, fed by the same lines the metrics
//! observer sees.
//!
//! Tracks just enough to reconstruct the share preimage on accepted
//! submits:
//!
//! - **`extranonce1`** + **`extranonce2_size`**: from the `mining.subscribe`
//!   response (server → miner). Pools may re-issue these mid-session via
//!   `mining.set_extranonce`; we honor that.
//! - **`current_difficulty`**: from `mining.set_difficulty` (server →
//!   miner). Used to encode the share leaf's `target_bits`.
//! - **`jobs[job_id]`**: from `mining.notify` (server → miner). When
//!   `clean_jobs` is true we drop prior jobs (the spec mandates miners
//!   abandon them). Capped at [`MAX_JOBS`] regardless to bound memory.
//!
//! Robust to malformed lines: parse functions return `Option`, and
//! [`SessionState::ingest`] silently skips anything it can't make sense of.
//! The metrics path in `observe.rs` keeps its own loose look at the same
//! traffic — they're independent.

use std::collections::HashMap;

use serde_json::Value;

use super::compact::{target_bits_from_difficulty, target_from_compact};
use super::header::{parse_be_u32_hex, parse_branch_entry_hex, parse_prev_hash_hex, JobTemplate};
use super::observe::Direction;

/// Hard cap on retained jobs. Pools rarely keep more than a handful in
/// flight; this just prevents an unbounded grow on a misbehaving upstream.
pub const MAX_JOBS: usize = 32;

#[derive(Debug, Default)]
pub struct SessionState {
    pub extranonce1: Option<Vec<u8>>,
    pub extranonce2_size: Option<usize>,
    pub current_difficulty: Option<f64>,
    pub jobs: HashMap<String, JobTemplate>,
    /// Difficulty in force when each job in `jobs` arrived. Stratum V1
    /// applies `mining.set_difficulty` to the jobs that follow it, so a
    /// share on an older job may be held (and accepted) at that job's
    /// difficulty rather than the latest one.
    job_difficulty: HashMap<String, f64>,
    /// Insertion order of `jobs`, used to evict the oldest when over cap.
    job_order: Vec<String>,
    /// `id → method` map for in-flight submits, so we can credit the
    /// matching response. Decoupled from the `observe` module's identical
    /// map (they don't share state — this one carries the parsed submit
    /// fields too).
    pending_submits: HashMap<i64, PendingSubmit>,
}

/// A `mining.submit` that's been parsed and is waiting on the pool's
/// accept/reject response so we can decide whether to commit a leaf.
#[derive(Debug, Clone)]
pub struct PendingSubmit {
    pub job_id: String,
    pub extranonce2: Vec<u8>,
    pub ntime: u32,
    pub nonce: u32,
    pub version_mask: Option<u32>,
    /// Difficulty in force at the moment of submit, captured to avoid
    /// races if `mining.set_difficulty` lands between submit and ack.
    pub difficulty_at_submit: Option<f64>,
    /// Difficulty in force when the share's job arrived (`None` if the job
    /// is unknown or came before any `mining.set_difficulty`). Differs from
    /// `difficulty_at_submit` when the pool moved difficulty in between.
    pub job_difficulty: Option<f64>,
    /// When the rig's submit reached the proxy on its way to the pool, ms
    /// since the Unix epoch (`None` for tests that build one by hand).
    pub submitted_ms: Option<u64>,
}

/// What makes a share the same share: its job, extranonce2, ntime, nonce
/// and version bits.
pub type ShareKey = (String, Vec<u8>, u32, u32, Option<u32>);

/// The [`ShareKey`] of a `mining.submit`'s params, if they parse.
pub fn submit_key(params: &[Value]) -> Option<ShareKey> {
    parse_submit_params(params, None).map(|p| p.key())
}

impl PendingSubmit {
    pub fn key(&self) -> ShareKey {
        (
            self.job_id.clone(),
            self.extranonce2.clone(),
            self.ntime,
            self.nonce,
            self.version_mask,
        )
    }

    /// The difficulty this share is worth: of the candidates (the one at
    /// submit and the one its job was issued under), the highest whose
    /// target `header` meets. `None` when it meets neither (or there is
    /// no candidate); see [`Self::fallback_difficulty`].
    pub fn proven_difficulty(&self, header: &[u8]) -> Option<f64> {
        let mut be = hashu_core::reliability::header_hash(header);
        be.reverse();
        [self.difficulty_at_submit, self.job_difficulty]
            .into_iter()
            .flatten()
            .filter(|d| be <= target_from_compact(target_bits_from_difficulty(*d)))
            .reduce(f64::max)
    }

    /// The lower candidate difficulty: what a share is credited at when
    /// its rebuilt header proves neither (never more than either claim).
    pub fn fallback_difficulty(&self) -> Option<f64> {
        [self.difficulty_at_submit, self.job_difficulty]
            .into_iter()
            .flatten()
            .reduce(f64::min)
    }
}

/// What `ingest` decided to do with a line. Carries enough info for the
/// caller to act on *accepted* shares without having to re-parse anything.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Nothing,
    SubscribeAck,
    SetDifficulty(f64),
    NotifyJob(String),
    SubmitOpened(i64),
    SubmitAccepted {
        id: i64,
        submit: PendingSubmit,
        // Boxed: the inline form makes `SessionEvent` ~256 bytes thanks to
        // `JobTemplate`'s prevhash + merkle_branch. The accepted-share path
        // is rare enough that one heap alloc is fine.
        job: Box<JobTemplate>,
        extranonce1: Vec<u8>,
    },
    /// The pool refused a submit. `job` and `extranonce1` are there when
    /// the proxy still knows them (then the header can be rebuilt);
    /// `reason` is the pool's error message.
    SubmitRejected {
        id: i64,
        submit: PendingSubmit,
        job: Option<Box<JobTemplate>>,
        extranonce1: Option<Vec<u8>>,
        reason: Option<String>,
    },
}

/// A pool's error as text: `[code, "message", ...]` (stratum v1), a string,
/// or anything else as JSON. `None` for a missing or null error.
pub fn reject_reason(e: Option<&Value>) -> Option<String> {
    match e? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Array(a) => match a.get(1) {
            Some(Value::String(s)) => Some(s.clone()),
            _ => Some(Value::Array(a.clone()).to_string()),
        },
        other => Some(other.to_string()),
    }
}

impl SessionState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inspect a stratum line and update state. Returns a [`SessionEvent`]
    /// describing the parse result so the caller can act (most useful on
    /// `SubmitAccepted`, which carries everything needed to build a share
    /// leaf without further state lookups).
    pub fn ingest(&mut self, line: &str, direction: Direction) -> SessionEvent {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return SessionEvent::Nothing;
        }
        let v: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => return SessionEvent::Nothing,
        };

        match direction {
            Direction::M2P => self.ingest_m2p(&v),
            Direction::P2M => self.ingest_p2m(&v),
        }
    }

    fn ingest_m2p(&mut self, v: &Value) -> SessionEvent {
        let method = v.get("method").and_then(|m| m.as_str());
        let id = v.get("id").and_then(|x| x.as_i64());
        if method != Some("mining.submit") {
            return SessionEvent::Nothing;
        }
        let id = match id {
            Some(i) => i,
            None => return SessionEvent::Nothing,
        };
        let params = match v.get("params").and_then(|p| p.as_array()) {
            Some(p) => p,
            None => return SessionEvent::Nothing,
        };
        let mut pending = match parse_submit_params(params, self.current_difficulty) {
            Some(p) => p,
            None => return SessionEvent::Nothing,
        };
        pending.job_difficulty = self.job_difficulty.get(&pending.job_id).copied();
        self.pending_submits.insert(id, pending);
        SessionEvent::SubmitOpened(id)
    }

    fn ingest_p2m(&mut self, v: &Value) -> SessionEvent {
        // Notifications carry a method and id=null; responses carry an id
        // and no method. Treat each separately.
        let method = v.get("method").and_then(|m| m.as_str());
        let id = v.get("id").and_then(|x| x.as_i64());

        if let Some(method) = method {
            return self.ingest_p2m_notification(method, v);
        }

        let id = match id {
            Some(i) => i,
            None => return SessionEvent::Nothing,
        };
        let pending = match self.pending_submits.remove(&id) {
            Some(p) => p,
            None => return SessionEvent::Nothing,
        };
        let accepted = matches!(v.get("result").and_then(|r| r.as_bool()), Some(true));
        if !accepted {
            return SessionEvent::SubmitRejected {
                id,
                job: self.jobs.get(&pending.job_id).cloned().map(Box::new),
                extranonce1: self.extranonce1.clone(),
                submit: pending,
                reason: reject_reason(v.get("error")),
            };
        }

        let job = match self.jobs.get(&pending.job_id) {
            Some(j) => j.clone(),
            None => return SessionEvent::Nothing,
        };
        let en1 = match self.extranonce1.clone() {
            Some(e) => e,
            None => return SessionEvent::Nothing,
        };
        SessionEvent::SubmitAccepted {
            id,
            submit: pending,
            job: Box::new(job),
            extranonce1: en1,
        }
    }

    fn ingest_p2m_notification(&mut self, method: &str, v: &Value) -> SessionEvent {
        let params = v.get("params").and_then(|p| p.as_array());
        match method {
            "mining.set_difficulty" => {
                match params.and_then(|p| p.first()).and_then(|x| x.as_f64()) {
                    Some(d) => {
                        self.current_difficulty = Some(d);
                        SessionEvent::SetDifficulty(d)
                    }
                    None => SessionEvent::Nothing,
                }
            }
            "mining.set_extranonce" => {
                if let Some(p) = params {
                    self.absorb_extranonce(p);
                }
                SessionEvent::Nothing
            }
            "mining.notify" => match params.and_then(|p| parse_notify_params(p.as_slice())) {
                Some(job) => {
                    let id = job.job_id.clone();
                    let clean_jobs = v
                        .get("params")
                        .and_then(|p| p.as_array())
                        .and_then(|p| p.get(8))
                        .and_then(|c| c.as_bool())
                        .unwrap_or(false);
                    if clean_jobs {
                        self.jobs.clear();
                        self.job_difficulty.clear();
                        self.job_order.clear();
                    }
                    self.insert_job(id.clone(), job);
                    SessionEvent::NotifyJob(id)
                }
                None => SessionEvent::Nothing,
            },
            _ => SessionEvent::Nothing,
        }
    }

    fn insert_job(&mut self, id: String, job: JobTemplate) {
        if !self.jobs.contains_key(&id) {
            self.job_order.push(id.clone());
            while self.job_order.len() > MAX_JOBS {
                let evict = self.job_order.remove(0);
                self.jobs.remove(&evict);
                self.job_difficulty.remove(&evict);
            }
        }
        match self.current_difficulty {
            Some(d) => self.job_difficulty.insert(id.clone(), d),
            None => self.job_difficulty.remove(&id),
        };
        self.jobs.insert(id, job);
    }

    /// Subscribe responses are id-correlated to the miner's request. We
    /// don't track the request id, so we accept any response whose
    /// `result` shape matches `[subscriptions, extranonce1_hex,
    /// extranonce2_size_int]`. This is the canonical Stratum V1 mining
    /// subscribe response and isn't used by other methods.
    pub fn try_absorb_subscribe_response(&mut self, line: &str) -> bool {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return false;
        }
        let v: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => return false,
        };
        if v.get("method").and_then(|m| m.as_str()).is_some() {
            return false; // notifications never carry a result tuple
        }
        let result = match v.get("result").and_then(|r| r.as_array()) {
            Some(r) => r,
            None => return false,
        };
        if result.len() != 3 {
            return false;
        }
        let en1_hex = match result[1].as_str() {
            Some(s) => s,
            None => return false,
        };
        let en2_size = match result[2].as_u64() {
            Some(n) => n as usize,
            None => return false,
        };
        let en1 = match hex::decode(en1_hex) {
            Ok(b) => b,
            Err(_) => return false,
        };
        self.extranonce1 = Some(en1);
        self.extranonce2_size = Some(en2_size);
        true
    }

    fn absorb_extranonce(&mut self, params: &[Value]) {
        let en1_hex = params.first().and_then(|x| x.as_str());
        let en2_size = params.get(1).and_then(|x| x.as_u64());
        if let (Some(hex_s), Some(sz)) = (en1_hex, en2_size) {
            if let Ok(b) = hex::decode(hex_s) {
                self.extranonce1 = Some(b);
                self.extranonce2_size = Some(sz as usize);
            }
        }
    }
}

fn parse_submit_params(params: &[Value], current_difficulty: Option<f64>) -> Option<PendingSubmit> {
    // Standard form:
    //   [worker, job_id, extranonce2_hex, ntime_hex, nonce_hex,
    //    (optional) version_mask_hex]
    if params.len() < 5 {
        return None;
    }
    let job_id = params[1].as_str()?.to_string();
    let extranonce2 = hex::decode(params[2].as_str()?).ok()?;
    let ntime = parse_be_u32_hex(params[3].as_str()?, "submit.ntime").ok()?;
    let nonce = parse_be_u32_hex(params[4].as_str()?, "submit.nonce").ok()?;
    let version_mask = match params.get(5).and_then(|x| x.as_str()) {
        Some(s) => Some(parse_be_u32_hex(s, "submit.version_mask").ok()?),
        None => None,
    };
    Some(PendingSubmit {
        job_id,
        extranonce2,
        ntime,
        nonce,
        version_mask,
        difficulty_at_submit: current_difficulty,
        job_difficulty: None,
        submitted_ms: Some(now_ms()),
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

fn parse_notify_params(params: &[Value]) -> Option<JobTemplate> {
    // [job_id, prevhash, coinb1, coinb2, merkle_branch, version, nbits,
    //  ntime, clean_jobs]
    if params.len() < 9 {
        return None;
    }
    let job_id = params[0].as_str()?.to_string();
    let prev_hash = parse_prev_hash_hex(params[1].as_str()?).ok()?;
    let coinb1 = hex::decode(params[2].as_str()?).ok()?;
    let coinb2 = hex::decode(params[3].as_str()?).ok()?;
    let branch_arr = params[4].as_array()?;
    let mut merkle_branch = Vec::with_capacity(branch_arr.len());
    for entry in branch_arr {
        let s = entry.as_str()?;
        merkle_branch.push(parse_branch_entry_hex(s).ok()?);
    }
    let version = parse_be_u32_hex(params[5].as_str()?, "notify.version").ok()?;
    let nbits = parse_be_u32_hex(params[6].as_str()?, "notify.nbits").ok()?;
    let ntime = parse_be_u32_hex(params[7].as_str()?, "notify.ntime").ok()?;
    Some(JobTemplate {
        job_id,
        prev_hash,
        coinb1,
        coinb2,
        merkle_branch,
        version,
        nbits,
        ntime,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notify_line(job_id: &str) -> String {
        // 32-byte prevhash hex (all 0x11 — wire = natural for this constant
        // pattern), coinb1/coinb2 of 4 bytes each, no merkle branch, version
        // 0x20000000, nbits 0x1d00ffff, ntime 0x60000000, clean_jobs=false.
        format!(
            r#"{{"id":null,"method":"mining.notify","params":["{}","{}","aabbccdd","11223344",[],"20000000","1d00ffff","60000000",false]}}"#,
            job_id,
            "11".repeat(32),
        )
    }

    fn subscribe_response_line() -> String {
        r#"{"id":1,"result":[[["mining.set_difficulty","sub1"],["mining.notify","sub2"]],"abcdef01",4],"error":null}"#
            .to_string()
    }

    #[test]
    fn lines_it_cannot_use_change_nothing() {
        let mut s = SessionState::new();
        let nothing = |e: SessionEvent| matches!(e, SessionEvent::Nothing);
        for l in [
            "   ",
            "not json",
            r#"{"id":7,"method":"mining.submit"}"#,
            r#"{"method":"mining.submit","params":[]}"#,
            r#"{"id":7,"method":"mining.submit","params":["w","j","zz","00000000","00000000"]}"#,
            r#"{"id":7,"method":"mining.submit","params":["w","j","00","00000000","00000000","xyz"]}"#,
        ] {
            assert!(nothing(s.ingest(l, Direction::M2P)), "{l}");
        }
        for l in [
            r#"{"result":true}"#,
            r#"{"id":99,"result":true}"#,
            r#"{"id":null,"method":"mining.set_difficulty","params":["x"]}"#,
            r#"{"id":null,"method":"mining.set_extranonce"}"#,
            r#"{"id":null,"method":"mining.notify","params":["j"]}"#,
            r#"{"id":null,"method":"client.show_message","params":["hi"]}"#,
        ] {
            assert!(nothing(s.ingest(l, Direction::P2M)), "{l}");
        }
        // A bad merkle branch entry spoils the job.
        let bad = notify_line("j").replace("[]", r#"["zz"]"#);
        assert!(nothing(s.ingest(&bad, Direction::P2M)));
        for l in [
            "",
            "nope",
            r#"{"method":"x","result":[1,"00",4]}"#,
            r#"{"id":1}"#,
            r#"{"id":1,"result":[1,2]}"#,
            r#"{"id":1,"result":[1,2,4]}"#,
            r#"{"id":1,"result":[1,"00","x"]}"#,
            r#"{"id":1,"result":[1,"zz",4]}"#,
        ] {
            assert!(!s.try_absorb_subscribe_response(l), "{l}");
        }
        // An accepted submit for a job it never saw, or before the
        // extranonce is known, credits nothing.
        let submit =
            r#"{"id":5,"method":"mining.submit","params":["w","gone","00","00000000","00000000"]}"#;
        assert!(matches!(
            s.ingest(submit, Direction::M2P),
            SessionEvent::SubmitOpened(5)
        ));
        assert!(nothing(
            s.ingest(r#"{"id":5,"result":true}"#, Direction::P2M)
        ));
        assert!(matches!(
            s.ingest(&notify_line("j1"), Direction::P2M),
            SessionEvent::NotifyJob(_)
        ));
        let submit = submit.replace("gone", "j1");
        assert!(matches!(
            s.ingest(&submit, Direction::M2P),
            SessionEvent::SubmitOpened(5)
        ));
        assert!(nothing(
            s.ingest(r#"{"id":5,"result":true}"#, Direction::P2M)
        ));
    }

    #[test]
    fn subscribe_response_populates_extranonces() {
        let mut s = SessionState::new();
        assert!(s.try_absorb_subscribe_response(&subscribe_response_line()));
        assert_eq!(
            s.extranonce1.as_deref(),
            Some(&[0xab, 0xcd, 0xef, 0x01][..])
        );
        assert_eq!(s.extranonce2_size, Some(4));
    }

    #[test]
    fn malformed_subscribe_response_is_no_op() {
        let mut s = SessionState::new();
        assert!(!s.try_absorb_subscribe_response("not json"));
        assert!(!s.try_absorb_subscribe_response(r#"{"id":1,"result":[1,2,3,4]}"#));
        assert!(s.extranonce1.is_none());
    }

    #[test]
    fn set_difficulty_records_value() {
        let mut s = SessionState::new();
        let line = r#"{"id":null,"method":"mining.set_difficulty","params":[1024]}"#;
        let ev = s.ingest(line, Direction::P2M);
        matches!(ev, SessionEvent::SetDifficulty(_));
        assert_eq!(s.current_difficulty, Some(1024.0));
    }

    #[test]
    fn notify_records_a_job() {
        let mut s = SessionState::new();
        let ev = s.ingest(&notify_line("J1"), Direction::P2M);
        assert!(matches!(ev, SessionEvent::NotifyJob(ref id) if id == "J1"));
        assert!(s.jobs.contains_key("J1"));
    }

    #[test]
    fn clean_jobs_clears_prior_notify() {
        let mut s = SessionState::new();
        s.ingest(&notify_line("J1"), Direction::P2M);
        // Build a clean_jobs=true variant
        let line = format!(
            r#"{{"id":null,"method":"mining.notify","params":["J2","{}","aabbccdd","11223344",[],"20000000","1d00ffff","60000000",true]}}"#,
            "11".repeat(32),
        );
        s.ingest(&line, Direction::P2M);
        assert!(!s.jobs.contains_key("J1"));
        assert!(s.jobs.contains_key("J2"));
    }

    #[test]
    fn job_cap_evicts_oldest() {
        let mut s = SessionState::new();
        for i in 0..(MAX_JOBS + 5) {
            s.ingest(&notify_line(&format!("J{i}")), Direction::P2M);
        }
        assert_eq!(s.jobs.len(), MAX_JOBS);
        // Earliest insertions are gone
        for i in 0..5 {
            assert!(!s.jobs.contains_key(&format!("J{i}")));
        }
        // Latest is retained
        assert!(s.jobs.contains_key(&format!("J{}", MAX_JOBS + 4)));
    }

    #[test]
    fn submit_then_accepted_yields_full_event() {
        let mut s = SessionState::new();
        assert!(s.try_absorb_subscribe_response(&subscribe_response_line()));
        s.ingest(
            r#"{"id":null,"method":"mining.set_difficulty","params":[1.0]}"#,
            Direction::P2M,
        );
        s.ingest(&notify_line("J1"), Direction::P2M);
        let submit = r#"{"id":42,"method":"mining.submit","params":["w.1","J1","11223344","60000001","deadbeef"]}"#;
        assert!(matches!(
            s.ingest(submit, Direction::M2P),
            SessionEvent::SubmitOpened(42)
        ));

        let resp = r#"{"id":42,"result":true,"error":null}"#;
        let ev = s.ingest(resp, Direction::P2M);
        match ev {
            SessionEvent::SubmitAccepted {
                id,
                submit,
                job,
                extranonce1,
            } => {
                assert_eq!(id, 42);
                assert_eq!(submit.job_id, "J1");
                assert_eq!(submit.nonce, 0xdead_beef);
                assert_eq!(submit.ntime, 0x6000_0001);
                assert_eq!(submit.difficulty_at_submit, Some(1.0));
                assert_eq!(job.job_id, "J1");
                assert_eq!(extranonce1, vec![0xab, 0xcd, 0xef, 0x01]);
            }
            other => panic!("expected SubmitAccepted, got {other:?}"),
        }
    }

    /// The bdiff difficulty whose target equals `header`'s hash.
    fn exact_difficulty(header: &[u8]) -> f64 {
        let mut be = hashu_core::reliability::header_hash(header);
        be.reverse();
        let hash = be.iter().fold(0.0f64, |acc, b| acc * 256.0 + *b as f64);
        65535.0 * 2f64.powi(208) / hash
    }

    fn set_difficulty(s: &mut SessionState, d: f64) {
        s.ingest(
            &format!(r#"{{"id":null,"method":"mining.set_difficulty","params":[{d}]}}"#),
            Direction::P2M,
        );
    }

    #[test]
    fn a_share_on_an_older_job_keeps_that_jobs_difficulty() {
        let mut s = SessionState::new();
        s.try_absorb_subscribe_response(&subscribe_response_line());
        set_difficulty(&mut s, 8.0);
        s.ingest(&notify_line("J1"), Direction::P2M);
        // Vardiff moves up; J2 comes after it, J1 keeps its difficulty.
        set_difficulty(&mut s, 64.0);
        s.ingest(&notify_line("J2"), Direction::P2M);
        let open = |s: &mut SessionState, id: i64, job: &str| {
            let line = format!(
                r#"{{"id":{id},"method":"mining.submit","params":["w","{job}","11223344","60000000","deadbeef"]}}"#
            );
            s.ingest(&line, Direction::M2P);
            match s.ingest(
                &format!(r#"{{"id":{id},"result":true,"error":null}}"#),
                Direction::P2M,
            ) {
                SessionEvent::SubmitAccepted { submit, .. } => submit,
                other => panic!("expected SubmitAccepted, got {other:?}"),
            }
        };
        let old = open(&mut s, 1, "J1");
        assert_eq!(
            (old.difficulty_at_submit, old.job_difficulty),
            (Some(64.0), Some(8.0))
        );
        let new = open(&mut s, 2, "J2");
        assert_eq!(
            (new.difficulty_at_submit, new.job_difficulty),
            (Some(64.0), Some(64.0))
        );
        // Jobs evicted or cleared take their difficulty with them.
        s.ingest(
            &notify_line("J3").replace("false]", "true]"),
            Direction::P2M,
        );
        assert!(s.job_difficulty.keys().eq(["J3"].iter()));
        s.ingest(
            r#"{"id":3,"method":"mining.submit","params":["w","J1","11223344","60000000","deadbeef"]}"#,
            Direction::M2P,
        );
        assert_eq!(s.pending_submits[&3].job_difficulty, None);
    }

    #[test]
    fn a_job_before_any_difficulty_has_none() {
        let mut s = SessionState::new();
        s.ingest(&notify_line("J1"), Direction::P2M);
        assert!(s.job_difficulty.is_empty());
    }

    #[test]
    fn proven_difficulty_is_the_highest_the_header_meets() {
        let header = [7u8; 80];
        let exact = exact_difficulty(&header);
        let sub = |at_submit: Option<f64>, at_job: Option<f64>| PendingSubmit {
            job_id: "J".into(),
            extranonce2: vec![],
            ntime: 0,
            nonce: 0,
            version_mask: None,
            difficulty_at_submit: at_submit,
            job_difficulty: at_job,
            submitted_ms: None,
        };
        let (low, high) = (exact / 4.0, exact * 4.0);
        // Raised after the job: the job's (lower) difficulty is the proof.
        let s = sub(Some(high), Some(low));
        assert_eq!(s.proven_difficulty(&header), Some(low));
        assert_eq!(s.fallback_difficulty(), Some(low));
        // Both met: the higher counts.
        let s = sub(Some(low / 2.0), Some(low));
        assert_eq!(s.proven_difficulty(&header), Some(low));
        // Neither met: no proof; the fallback is the lower claim.
        let s = sub(Some(high), Some(high * 2.0));
        assert_eq!(s.proven_difficulty(&header), None);
        assert_eq!(s.fallback_difficulty(), Some(high));
        // Only one known.
        let s = sub(Some(low), None);
        assert_eq!(s.proven_difficulty(&header), Some(low));
        let s = sub(None, None);
        assert_eq!(s.proven_difficulty(&header), None);
        assert_eq!(s.fallback_difficulty(), None);
    }

    #[test]
    fn submit_then_rejected_emits_rejected_event() {
        let mut s = SessionState::new();
        s.try_absorb_subscribe_response(&subscribe_response_line());
        s.ingest(&notify_line("J1"), Direction::P2M);
        let submit = r#"{"id":7,"method":"mining.submit","params":["w","J1","11223344","60000000","deadbeef"]}"#;
        s.ingest(submit, Direction::M2P);
        let resp = r#"{"id":7,"result":false,"error":[23,"Invalid","trace"]}"#;
        match s.ingest(resp, Direction::P2M) {
            SessionEvent::SubmitRejected {
                id,
                submit,
                job,
                extranonce1,
                reason,
            } => {
                assert_eq!(id, 7);
                assert_eq!(submit.nonce, 0xdead_beef);
                assert_eq!(job.unwrap().job_id, "J1");
                assert!(extranonce1.is_some());
                assert_eq!(reason.as_deref(), Some("Invalid"));
            }
            other => panic!("expected SubmitRejected, got {other:?}"),
        }
        // A rejected submit for a job the proxy never saw.
        let submit = r#"{"id":8,"method":"mining.submit","params":["w","JX","11223344","60000000","deadbeef"]}"#;
        s.ingest(submit, Direction::M2P);
        match s.ingest(r#"{"id":8,"result":null,"error":"stale"}"#, Direction::P2M) {
            SessionEvent::SubmitRejected { job, reason, .. } => {
                assert!(job.is_none());
                assert_eq!(reason.as_deref(), Some("stale"));
            }
            other => panic!("expected SubmitRejected, got {other:?}"),
        }
    }

    #[test]
    fn reject_reasons_read_as_text() {
        use serde_json::json;
        assert_eq!(reject_reason(None), None);
        assert_eq!(reject_reason(Some(&json!(null))), None);
        assert_eq!(
            reject_reason(Some(&json!([21, "Job not found"]))).as_deref(),
            Some("Job not found")
        );
        assert_eq!(reject_reason(Some(&json!([21]))).as_deref(), Some("[21]"));
        assert_eq!(
            reject_reason(Some(&json!({"code": 1}))).as_deref(),
            Some(r#"{"code":1}"#)
        );
    }

    #[test]
    fn accepted_response_without_job_or_extranonce_is_dropped() {
        let mut s = SessionState::new();
        // No subscribe → no extranonce1; no notify → no job.
        let submit = r#"{"id":1,"method":"mining.submit","params":["w","JX","11223344","60000000","deadbeef"]}"#;
        s.ingest(submit, Direction::M2P);
        let resp = r#"{"id":1,"result":true,"error":null}"#;
        assert!(matches!(
            s.ingest(resp, Direction::P2M),
            SessionEvent::Nothing
        ));
    }

    #[test]
    fn malformed_lines_are_no_op() {
        let mut s = SessionState::new();
        assert!(matches!(
            s.ingest("not json", Direction::M2P),
            SessionEvent::Nothing
        ));
        assert!(matches!(
            s.ingest("{}", Direction::P2M),
            SessionEvent::Nothing
        ));
        assert!(matches!(
            s.ingest("\n", Direction::M2P),
            SessionEvent::Nothing
        ));
    }

    #[test]
    fn version_mask_in_submit_is_captured() {
        let mut s = SessionState::new();
        s.try_absorb_subscribe_response(&subscribe_response_line());
        s.ingest(&notify_line("J1"), Direction::P2M);
        let submit = r#"{"id":9,"method":"mining.submit","params":["w","J1","11223344","60000000","deadbeef","00000004"]}"#;
        s.ingest(submit, Direction::M2P);
        let resp = r#"{"id":9,"result":true,"error":null}"#;
        match s.ingest(resp, Direction::P2M) {
            SessionEvent::SubmitAccepted { submit, .. } => {
                assert_eq!(submit.version_mask, Some(0x0000_0004));
            }
            other => panic!("expected SubmitAccepted, got {other:?}"),
        }
    }
}
