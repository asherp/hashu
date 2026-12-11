//! `GET /checkout/api/redemption/{id}/shares/ws`: a redemption's shares
//! pushed to its wallet over a WebSocket as they happen.
//!
//! The HTTP shares routes (`.../shares?from=n`, `.../shares/rejected`)
//! answer pages on request; this one sends the same shares the moment the
//! pool answers them, so the wallet can store each one and draw it
//! arriving. Messages are JSON text:
//!
//! - `{"type":"shares", ...}`: credited shares the mine already holds from
//!   `from` on, in the HTTP route's page shape (`from`, `next`,
//!   `leaf_count`, `more`, `root`, `shares`) plus `filled_tih`,
//!   `amount_tih` and `state`. Sent first (even when empty) and again
//!   whenever the stream has to catch up.
//! - `{"type":"share", seq, header, target_bits, ntime, credited_ms,
//!   filled_tih}`: one share, just credited. `filled_tih` is the
//!   redemption's delivered total right after it.
//! - `{"type":"rejected_shares", from, next, count, shares}`: shares the
//!   pool refused, from `rejected_from` on (sent at the start when there
//!   are any, and on catch-up).
//! - `{"type":"rejected", seq, header, target_bits, ntime, at_ms,
//!   reason}`: one share the pool just refused (never credited).
//! - `{"type":"end", leaf_count, root, rejected_count, filled_tih,
//!   state}`: the redemption has finished and every share was sent; the
//!   mine then closes.
//!
//! Each kind is sent in its own `seq` order with no gaps. Nothing names a
//! pool or worker. Anything the wallet sends is ignored. The mine pings
//! every [`PING_EVERY`] and holds at most [`MAX_SHARE_STREAMS`] streams.
//!
//! Memory: a stream reads its next page only once the socket has taken
//! everything queued before it, pages hold at most [`STREAM_PAGE_MAX`]
//! shares, and messages wait as compact JSON text. So a stream holds one
//! page and [`STREAM_BUFFER`] small messages at most, however long the
//! redemption's backlog and however slowly the wallet reads. (Building every page up front, as
//! `serde_json::Value`s in a 64-message channel, kept about 1 KB per share
//! per watcher: 250 wallets opening at `from=0` on a 2,000-share
//! redemption took ~500 MB.)

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hashu_core::redemption::{RedemptionId, RedemptionLedger, HASHES_PER_TIH};
use hashu_proxy::audit::{ShareAudit, ShareKind};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, OwnedSemaphorePermit};

use crate::checkout::{rejected_json, share_json, CheckoutState};

/// Most share streams the mine holds open at once.
pub const MAX_SHARE_STREAMS: usize = 256;
/// Most shares in one `shares` or `rejected_shares` page of a stream
/// (the HTTP route's pages can be larger).
pub const STREAM_PAGE_MAX: usize = 100;
/// Messages a stream queues ahead of its socket. Live `share` messages
/// (a few hundred bytes each) use them all; a page waits for the queue to
/// empty, so a stream holds one page at most.
pub const STREAM_BUFFER: usize = 64;
/// How often the mine pings an open stream.
pub const PING_EVERY: Duration = Duration::from_secs(20);
/// How often a quiet stream checks whether its redemption has ended.
pub const FINISH_CHECK: Duration = Duration::from_secs(5);
/// Wait after a redemption ends before the last catch-up, so a share
/// credited just before the end is in the tree.
pub const END_GRACE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct StreamQuery {
    /// First credited share (by `seq`) to send; the wallet passes what it
    /// holds.
    pub from: u64,
    /// First rejected share (by its own `seq`) to send.
    pub rejected_from: u64,
}

/// Timings of one stream (tests shorten them).
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub ping_every: Duration,
    pub finish_check: Duration,
    pub end_grace: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            ping_every: PING_EVERY,
            finish_check: FINISH_CHECK,
            end_grace: END_GRACE,
        }
    }
}

/// The route. Unknown or malformed ids, and a mine without a share record,
/// are refused before the upgrade with the HTTP route's answers.
pub async fn shares_ws(
    State(s): State<Arc<CheckoutState>>,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    let (rid, audit) = match open(&s, &id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let ws = match ws {
        Ok(ws) => ws,
        Err(e) => return e.into_response(),
    };
    let Ok(permit) = s.share_streams.clone().try_acquire_owned() else {
        return crate::checkout::err(StatusCode::SERVICE_UNAVAILABLE, "too many share streams");
    };
    let ledger = s.ledger.clone();
    ws.on_upgrade(move |socket| serve(socket, permit, ledger, audit, rid, q, Timing::default()))
}

fn open(s: &CheckoutState, id: &str) -> Result<(RedemptionId, Arc<ShareAudit>), Response> {
    use crate::checkout::{err, parse_id};
    let Some(rid) = parse_id(id) else {
        return Err(err(StatusCode::BAD_REQUEST, "bad redemption id"));
    };
    let Some(audit) = s.audit.clone() else {
        return Err(err(
            StatusCode::NOT_FOUND,
            "this mine keeps no share record",
        ));
    };
    if s.ledger.get(&rid).is_none() {
        return Err(err(StatusCode::NOT_FOUND, "unknown redemption"));
    }
    Ok((rid, audit))
}

/// Bridges [`pump`] to the socket: its messages out, pings, and the
/// wallet's close in.
pub async fn serve(
    mut socket: WebSocket,
    _permit: OwnedSemaphorePermit,
    ledger: Arc<RedemptionLedger>,
    audit: Arc<ShareAudit>,
    rid: RedemptionId,
    from: StreamQuery,
    timing: Timing,
) {
    let (tx, mut rx) = mpsc::channel::<String>(STREAM_BUFFER);
    let pump = tokio::spawn(pump(ledger, audit, rid, from, tx, timing));
    let mut ping = tokio::time::interval(timing.ping_every);
    ping.tick().await;
    loop {
        tokio::select! {
            m = rx.recv() => match m {
                Some(v) => {
                    if socket.send(Message::Text(v.into())).await.is_err() {
                        break;
                    }
                }
                None => {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            },
            _ = ping.tick() => {
                if socket.send(Message::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
            m = socket.recv() => match m {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }
    pump.abort();
}

fn filled_tih(hashes: u128) -> f64 {
    hashes as f64 / HASHES_PER_TIH as f64
}

/// Where one stream has got to.
struct Stream<'a> {
    ledger: &'a RedemptionLedger,
    audit: &'a ShareAudit,
    rid: RedemptionId,
    out: &'a mpsc::Sender<String>,
    /// Next credited and rejected `seq` to send.
    next: u64,
    rnext: u64,
}

impl<'a> Stream<'a> {
    async fn send(&self, v: Value) -> bool {
        self.out.send(v.to_string()).await.is_ok()
    }

    /// Room for a page: waits until the socket has taken everything
    /// queued, so the stream never holds more than one page (and the page
    /// waits as share records, before it is turned into JSON).
    async fn slot(&self) -> Option<mpsc::Permit<'a, String>> {
        let mut all = self.out.reserve_many(self.out.max_capacity()).await.ok()?;
        all.next()
    }

    /// Sends every share from where it is that the mine holds now, in
    /// pages. The first credited page goes out even when empty if
    /// `always`. False once the wallet has gone.
    async fn catch_up(&mut self, always: bool) -> bool {
        let mut first = always;
        loop {
            let page = self.audit.page(&self.rid, self.next, STREAM_PAGE_MAX);
            if page.leaves.is_empty() && !first {
                break;
            }
            let Some(slot) = self.slot().await else {
                return false;
            };
            first = false;
            let from = self.next;
            self.next += page.leaves.len() as u64;
            let r = self.ledger.get(&self.rid);
            let msg = json!({
                "type": "shares",
                "id": self.rid.to_string(),
                "from": from,
                "next": self.next,
                "leaf_count": page.leaf_count,
                "more": self.next < page.leaf_count,
                "root": page.root.map(hex::encode),
                "shares": page.leaves.iter().zip(&page.info).map(|(l, i)| share_json(l, i)).collect::<Vec<_>>(),
                "filled_tih": r.as_ref().map(|r| filled_tih(r.accumulated_hashes)),
                "amount_tih": r.as_ref().map(|r| r.amount_tih),
                "state": r.as_ref().map(|r| r.state.as_str()),
            });
            slot.send(msg.to_string());
            if page.leaves.is_empty() || self.next >= page.leaf_count {
                break;
            }
        }
        loop {
            let page = self
                .audit
                .rejected_page(&self.rid, self.rnext, STREAM_PAGE_MAX);
            if page.shares.is_empty() {
                return true;
            }
            let Some(slot) = self.slot().await else {
                return false;
            };
            let from = self.rnext;
            self.rnext += page.shares.len() as u64;
            let msg = json!({
                "type": "rejected_shares",
                "from": from,
                "next": self.rnext,
                "count": page.count,
                "shares": page.shares.iter().map(rejected_json).collect::<Vec<_>>(),
            });
            slot.send(msg.to_string());
        }
    }
}

/// The stream itself, as JSON messages on `out`; returns when the
/// redemption has ended (after sending `end`) or the wallet has gone.
pub async fn pump(
    ledger: Arc<RedemptionLedger>,
    audit: Arc<ShareAudit>,
    rid: RedemptionId,
    from: StreamQuery,
    out: mpsc::Sender<String>,
    timing: Timing,
) {
    // Subscribe before reading the tree, so nothing falls between.
    let mut events = audit.subscribe();
    let mut st = Stream {
        ledger: &ledger,
        audit: &audit,
        rid,
        out: &out,
        next: from.from,
        rnext: from.rejected_from,
    };
    if !st.catch_up(true).await {
        return;
    }
    let mut check = tokio::time::interval(timing.finish_check);
    check.tick().await;
    loop {
        if ledger.get(&rid).is_none_or(|r| r.is_finished()) {
            tokio::time::sleep(timing.end_grace).await;
            if !st.catch_up(false).await {
                return;
            }
            let head = audit.head(&rid);
            let r = ledger.get(&rid);
            let _ = st
                .send(json!({
                    "type": "end",
                    "leaf_count": head.leaf_count,
                    "root": head.root.map(hex::encode),
                    "rejected_count": audit.rejected_page(&rid, 0, 0).count,
                    "filled_tih": r.as_ref().map(|r| filled_tih(r.accumulated_hashes)),
                    "state": r.as_ref().map(|r| r.state.as_str()),
                }))
                .await;
            return;
        }
        tokio::select! {
            ev = events.recv() => {
                let sent = match ev {
                    Ok(e) if e.id != rid => true,
                    Ok(e) => match e.kind {
                        ShareKind::Accepted { leaf, .. } if leaf.seq < st.next => true,
                        ShareKind::Accepted { leaf, info } if leaf.seq == st.next => {
                            let mut v = share_json(&leaf, &info);
                            v["type"] = json!("share");
                            if v["filled_tih"].is_null() {
                                v["filled_tih"] = json!(ledger
                                    .get(&rid)
                                    .map(|r| filled_tih(r.accumulated_hashes))
                                    .unwrap_or_default());
                            }
                            st.next += 1;
                            st.send(v).await
                        }
                        ShareKind::Rejected(r) if r.seq < st.rnext => true,
                        ShareKind::Rejected(r) if r.seq == st.rnext => {
                            let mut v = rejected_json(&r);
                            v["type"] = json!("rejected");
                            st.rnext += 1;
                            st.send(v).await
                        }
                        // A gap: re-read from the tree.
                        _ => st.catch_up(false).await,
                    },
                    // It fell behind: re-read from the tree.
                    Err(RecvError::Lagged(_)) => st.catch_up(false).await,
                    Err(RecvError::Closed) => return,
                };
                if !sent {
                    return;
                }
            }
            _ = check.tick() => {}
            _ = out.closed() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hashu_core::redemption::Redemption;

    fn rid(n: u8) -> RedemptionId {
        RedemptionId::from_bytes([n; 16])
    }

    fn q(from: u64) -> StreamQuery {
        StreamQuery {
            from,
            rejected_from: 0,
        }
    }

    fn fast() -> Timing {
        Timing {
            ping_every: Duration::from_millis(50),
            finish_check: Duration::from_millis(20),
            end_grace: Duration::from_millis(10),
        }
    }

    fn setup(amount_tih: u64) -> (Arc<RedemptionLedger>, Arc<ShareAudit>) {
        let ledger = Arc::new(RedemptionLedger::new());
        ledger
            .open(Redemption::new(
                rid(1),
                amount_tih,
                "stratum+tcp://p:3333".into(),
                "w".into(),
            ))
            .unwrap();
        (ledger, Arc::new(ShareAudit::new()))
    }

    async fn recv(rx: &mut mpsc::Receiver<String>) -> Value {
        let text = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("a message")
            .expect("stream open");
        serde_json::from_str(&text).expect("JSON text")
    }

    /// The load test's leak: every stream built its whole backlog at once.
    /// Now a stream holds one page ahead of its socket, however long the
    /// backlog, and the pages still join up with no gaps.
    #[tokio::test]
    async fn a_long_backlog_is_built_one_page_at_a_time() {
        let (ledger, audit) = setup(8);
        let n = STREAM_PAGE_MAX * 20 + 7;
        for i in 0..n as u32 {
            audit.append(rid(1), vec![(i % 200) as u8; 80], 0x1d00_ffff, i);
        }
        let (tx, mut rx) = mpsc::channel(STREAM_BUFFER);
        let task = tokio::spawn(pump(
            ledger.clone(),
            audit.clone(),
            rid(1),
            q(0),
            tx,
            fast(),
        ));
        // A wallet that doesn't read: the stream waits with one page ready.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(rx.len(), 1, "one page queued, the rest unread");
        assert!(!task.is_finished());

        let mut next = 0;
        while next < n {
            let page = recv(&mut rx).await;
            assert_eq!(page["type"], "shares");
            assert_eq!(page["from"], next);
            let shares = page["shares"].as_array().unwrap();
            assert!(!shares.is_empty() && shares.len() <= STREAM_PAGE_MAX);
            assert!(rx.len() <= 1, "never more than one page ahead");
            next += shares.len();
            assert_eq!(page["more"], next < n);
        }
        drop(rx);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_wallet_gone_between_pages_stops_the_backlog() {
        let (ledger, audit) = setup(8);
        for i in 0..(STREAM_PAGE_MAX * 3) as u32 {
            audit.append(rid(1), vec![1; 80], 0x1d00_ffff, i);
        }
        for i in 0..(STREAM_PAGE_MAX * 3) as u32 {
            audit.reject(rid(1), vec![], 0x1d00_ffff, i, None);
        }
        // Gone after the first credited page.
        let (tx, mut rx) = mpsc::channel(STREAM_BUFFER);
        let task = tokio::spawn(pump(
            ledger.clone(),
            audit.clone(),
            rid(1),
            q(0),
            tx,
            fast(),
        ));
        assert_eq!(recv(&mut rx).await["type"], "shares");
        drop(rx);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();

        // Gone after the first rejected page.
        let (tx, mut rx) = mpsc::channel(STREAM_BUFFER);
        let from = StreamQuery {
            from: (STREAM_PAGE_MAX * 3) as u64,
            rejected_from: 0,
        };
        let task = tokio::spawn(pump(ledger, audit, rid(1), from, tx, fast()));
        assert_eq!(recv(&mut rx).await["type"], "shares");
        assert_eq!(recv(&mut rx).await["type"], "rejected_shares");
        drop(rx);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn backlog_then_live_shares_then_end() {
        let (ledger, audit) = setup(8);
        for i in 0..3u32 {
            audit.append(rid(1), vec![i as u8; 80], 0x1d00_ffff, i);
        }
        // Another redemption's share is never sent.
        audit.append(rid(2), vec![7; 80], 0x1d00_ffff, 0);
        let (tx, mut rx) = mpsc::channel(64);
        let task = tokio::spawn(pump(
            ledger.clone(),
            audit.clone(),
            rid(1),
            q(1),
            tx,
            fast(),
        ));

        let first = recv(&mut rx).await;
        assert_eq!(first["type"], "shares");
        assert_eq!(first["from"], 1);
        assert_eq!(first["next"], 3);
        assert_eq!(first["leaf_count"], 3);
        assert_eq!(first["amount_tih"], 8);
        assert_eq!(first["state"], "pending");
        assert_eq!(first["shares"].as_array().unwrap().len(), 2);
        assert_eq!(first["shares"][0]["seq"], 1);

        // Live: from the crediter (with the total) and without it.
        audit.append(rid(2), vec![8; 80], 0x1d00_ffff, 0);
        audit.append_credited(
            rid(1),
            vec![3; 80],
            0x1d00_ffff,
            3,
            Some(HASHES_PER_TIH * 3),
        );
        let s = recv(&mut rx).await;
        assert_eq!(
            (s["type"].as_str(), s["seq"].as_u64()),
            (Some("share"), Some(3))
        );
        assert_eq!(s["filled_tih"], 3.0);
        assert_eq!(s["header"], hex::encode([3u8; 80]));
        assert!(s["credited_ms"].as_u64().unwrap() > 0);
        audit.append(rid(1), vec![4; 80], 0x1d00_ffff, 4);
        let s = recv(&mut rx).await;
        assert_eq!(s["seq"], 4);
        assert_eq!(s["filled_tih"], 0.0, "the ledger's total, none credited");

        // Finishing: the last shares and the tree's head, then it closes.
        audit.append(rid(1), vec![5; 80], 0x1d00_ffff, 5);
        ledger.credit_share(&rid(1), 1e9).unwrap();
        let mut last = recv(&mut rx).await;
        while last["type"] != "end" {
            last = recv(&mut rx).await;
        }
        assert_eq!(last["type"], "end");
        assert_eq!(last["leaf_count"], 6);
        assert_eq!(last["state"], "completed");
        assert_eq!(last["root"], hex::encode(audit.head(&rid(1)).root.unwrap()));
        task.await.unwrap();
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn rejected_shares_stream_too() {
        let (ledger, audit) = setup(8);
        for i in 0..3u32 {
            audit.reject(
                rid(1),
                vec![i as u8; 80],
                0x1d00_ffff,
                i,
                Some(format!("r{i}")),
            );
        }
        let (tx, mut rx) = mpsc::channel(64);
        let from = StreamQuery {
            from: 0,
            rejected_from: 1,
        };
        let task = tokio::spawn(pump(
            ledger.clone(),
            audit.clone(),
            rid(1),
            from,
            tx,
            fast(),
        ));
        assert_eq!(recv(&mut rx).await["type"], "shares");
        let r = recv(&mut rx).await;
        assert_eq!(r["type"], "rejected_shares");
        assert_eq!(
            (r["from"].as_u64(), r["next"].as_u64(), r["count"].as_u64()),
            (Some(1), Some(3), Some(3))
        );
        assert_eq!(r["shares"][0]["reason"], "r1");

        audit.reject(rid(2), vec![], 0x1d00_ffff, 0, None);
        audit.reject(rid(1), vec![], 0x1d00_ffff, 9, None);
        let r = recv(&mut rx).await;
        assert_eq!(
            (r["type"].as_str(), r["seq"].as_u64()),
            (Some("rejected"), Some(3))
        );
        assert!(r["header"].is_null() && r["reason"].is_null());

        audit.append(rid(1), vec![1; 80], 0x1d00_ffff, 1);
        assert_eq!(recv(&mut rx).await["type"], "share");
        ledger.credit_share(&rid(1), 1e9).unwrap();
        let end = recv(&mut rx).await;
        assert_eq!(end["type"], "end");
        assert_eq!(end["rejected_count"], 4);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_rejected_gap_is_read_back_from_the_journal() {
        let (ledger, audit) = setup(8);
        // Room for the first page only, so the broadcast overflows.
        let (tx, mut rx) = mpsc::channel(1);
        let task = tokio::spawn(pump(
            ledger.clone(),
            audit.clone(),
            rid(1),
            q(0),
            tx,
            fast(),
        ));
        recv(&mut rx).await;
        let n = hashu_proxy::audit::SHARE_EVENTS_BUFFER as u32 + 5;
        for i in 0..n {
            audit.reject(rid(1), vec![], 0x1d00_ffff, i, None);
        }
        let mut seqs = Vec::new();
        while seqs.len() < n as usize {
            let m = recv(&mut rx).await;
            match m["type"].as_str() {
                Some("rejected") => seqs.push(m["seq"].as_u64().unwrap()),
                Some("rejected_shares") => seqs.extend(
                    m["shares"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|s| s["seq"].as_u64().unwrap()),
                ),
                Some("shares") => {}
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(seqs, (0..u64::from(n)).collect::<Vec<_>>());
        drop(rx);
        audit.reject(rid(1), vec![], 0x1d00_ffff, 0, None);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_finished_redemption_sends_everything_and_ends() {
        let (ledger, audit) = setup(1);
        for i in 0..(STREAM_PAGE_MAX as u32 + 2) {
            audit.append(rid(1), vec![(i % 200) as u8; 80], 0x1d00_ffff, i);
        }
        ledger.credit_share(&rid(1), 1e9).unwrap();
        let (tx, mut rx) = mpsc::channel(STREAM_BUFFER);
        let task = tokio::spawn(pump(ledger, audit, rid(1), q(0), tx, fast()));
        let a = recv(&mut rx).await;
        assert_eq!(a["shares"].as_array().unwrap().len(), STREAM_PAGE_MAX);
        assert_eq!(a["more"], true);
        let b = recv(&mut rx).await;
        assert_eq!(b["from"], STREAM_PAGE_MAX);
        assert_eq!(b["shares"].as_array().unwrap().len(), 2);
        let end = recv(&mut rx).await;
        assert_eq!(end["type"], "end");
        assert_eq!(end["leaf_count"], STREAM_PAGE_MAX + 2);
        assert!(rx.recv().await.is_none());
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_lagging_stream_catches_up_from_the_tree() {
        let (ledger, audit) = setup(8);
        // Room for the first page only: the pump blocks while the
        // broadcast buffer overflows behind it.
        let (tx, mut rx) = mpsc::channel(1);
        let task = tokio::spawn(pump(
            ledger.clone(),
            audit.clone(),
            rid(1),
            q(0),
            tx,
            fast(),
        ));
        let first = recv(&mut rx).await;
        assert_eq!(first["leaf_count"], 0);
        let n = hashu_proxy::audit::SHARE_EVENTS_BUFFER as u32 + 10;
        for i in 0..n {
            audit.append(rid(1), vec![(i % 200) as u8; 80], 0x1d00_ffff, i);
        }
        let mut seqs = Vec::new();
        while seqs.len() < n as usize {
            let m = recv(&mut rx).await;
            match m["type"].as_str() {
                Some("share") => seqs.push(m["seq"].as_u64().unwrap()),
                Some("shares") => seqs.extend(
                    m["shares"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|s| s["seq"].as_u64().unwrap()),
                ),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(
            seqs,
            (0..u64::from(n)).collect::<Vec<_>>(),
            "in order, no gaps"
        );
        drop(rx);
        audit.append(rid(1), vec![1; 80], 0x1d00_ffff, 0);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_wallet_that_leaves_stops_the_stream() {
        let (ledger, audit) = setup(8);
        // Gone before the first page.
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        pump(ledger.clone(), audit.clone(), rid(1), q(0), tx, fast()).await;

        // Gone while waiting for shares.
        let (tx, mut rx) = mpsc::channel(1);
        let task = tokio::spawn(pump(
            ledger.clone(),
            audit.clone(),
            rid(1),
            q(0),
            tx,
            fast(),
        ));
        recv(&mut rx).await;
        drop(rx);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();

        // Gone before a live share is sent.
        let (tx, mut rx) = mpsc::channel(1);
        let task = tokio::spawn(pump(
            ledger.clone(),
            audit.clone(),
            rid(1),
            q(0),
            tx,
            fast(),
        ));
        recv(&mut rx).await;
        let closer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(rx);
        });
        audit.append(rid(1), vec![1; 80], 0x1d00_ffff, 0);
        audit.append(rid(1), vec![2; 80], 0x1d00_ffff, 1);
        closer.await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn an_unknown_redemption_ends_at_once() {
        let ledger = Arc::new(RedemptionLedger::new());
        let audit = Arc::new(ShareAudit::new());
        let (tx, mut rx) = mpsc::channel(8);
        pump(ledger, audit, rid(9), q(0), tx, fast()).await;
        let first = recv(&mut rx).await;
        assert!(first["state"].is_null());
        assert_eq!(recv(&mut rx).await["type"], "end");
    }
}
