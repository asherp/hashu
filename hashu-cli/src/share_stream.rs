//! `GET /checkout/api/redemption/{id}/shares/ws`: a redemption's shares
//! pushed to its wallet over a WebSocket as they are mined.
//!
//! The HTTP shares route (`.../shares?from=n`) answers pages on request;
//! this one sends the same shares the moment the proxy credits them, so the
//! wallet can store each one and draw it arriving. Messages are JSON text:
//!
//! - `{"type":"shares", ...}`: what the mine already holds from `from` on,
//!   in the HTTP route's page shape (`from`, `next`, `leaf_count`, `more`,
//!   `root`, `shares`) plus `filled_tih`, `amount_tih` and `state`. Sent
//!   first (even when empty) and again whenever the stream has to catch up.
//! - `{"type":"share", seq, header, target_bits, ntime, credited_ms,
//!   filled_tih}`: one share, just credited. `filled_tih` is the
//!   redemption's delivered total right after it.
//! - `{"type":"end", leaf_count, root, filled_tih, state}`: the redemption
//!   has finished and every share was sent; the mine then closes.
//!
//! Shares are sent in `seq` order with no gaps. Nothing names a pool or
//! worker. Anything the wallet sends is ignored. The mine pings every
//! [`PING_EVERY`] and holds at most [`MAX_SHARE_STREAMS`] streams.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hashu_core::redemption::{RedemptionId, RedemptionLedger, HASHES_PER_TIH};
use hashu_proxy::audit::{ShareAudit, ShareEvent};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, OwnedSemaphorePermit};

use crate::checkout::{CheckoutState, SHARES_PAGE_MAX};

/// Most share streams the mine holds open at once.
pub const MAX_SHARE_STREAMS: usize = 256;
/// How often the mine pings an open stream.
pub const PING_EVERY: Duration = Duration::from_secs(20);
/// How often a quiet stream checks whether its redemption has ended.
pub const FINISH_CHECK: Duration = Duration::from_secs(5);
/// Wait after a redemption ends before the last catch-up, so a share
/// credited just before the end is in the tree.
pub const END_GRACE: Duration = Duration::from_millis(500);

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct StreamQuery {
    /// First share (by `seq`) to send; the wallet passes what it holds.
    pub from: u64,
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
    ws.on_upgrade(move |socket| {
        serve(
            socket,
            permit,
            ledger,
            audit,
            rid,
            q.from,
            Timing::default(),
        )
    })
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
    from: u64,
    timing: Timing,
) {
    let (tx, mut rx) = mpsc::channel::<Value>(64);
    let pump = tokio::spawn(pump(ledger, audit, rid, from, tx, timing));
    let mut ping = tokio::time::interval(timing.ping_every);
    ping.tick().await;
    loop {
        tokio::select! {
            m = rx.recv() => match m {
                Some(v) => {
                    if socket.send(Message::Text(v.to_string().into())).await.is_err() {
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

fn share_json(e: &ShareEvent, filled: f64) -> Value {
    json!({
        "type": "share",
        "seq": e.leaf.seq,
        "header": hex::encode(&e.leaf.preimage),
        "target_bits": e.leaf.target_bits,
        "ntime": e.leaf.ntime,
        "credited_ms": e.credited_ms,
        "filled_tih": filled,
    })
}

/// Sends every share from `*next` the tree holds now, in pages, and moves
/// `*next` past them. The first page goes out even when empty. False once
/// the wallet has gone.
async fn catch_up(
    ledger: &RedemptionLedger,
    audit: &ShareAudit,
    rid: &RedemptionId,
    next: &mut u64,
    out: &mpsc::Sender<Value>,
    always: bool,
) -> bool {
    let mut first = always;
    loop {
        let page = audit.page(rid, *next, SHARES_PAGE_MAX);
        if page.leaves.is_empty() && !first {
            return true;
        }
        first = false;
        let from = *next;
        *next += page.leaves.len() as u64;
        let r = ledger.get(rid);
        let msg = json!({
            "type": "shares",
            "id": rid.to_string(),
            "from": from,
            "next": *next,
            "leaf_count": page.leaf_count,
            "more": *next < page.leaf_count,
            "root": page.root.map(hex::encode),
            "shares": page.leaves.iter().map(|l| json!({
                "seq": l.seq,
                "header": hex::encode(&l.preimage),
                "target_bits": l.target_bits,
                "ntime": l.ntime,
            })).collect::<Vec<_>>(),
            "filled_tih": r.as_ref().map(|r| filled_tih(r.accumulated_hashes)),
            "amount_tih": r.as_ref().map(|r| r.amount_tih),
            "state": r.as_ref().map(|r| r.state.as_str()),
        });
        if out.send(msg).await.is_err() {
            return false;
        }
        if page.leaves.is_empty() || *next >= page.leaf_count {
            return true;
        }
    }
}

/// The stream itself, as JSON messages on `out`; returns when the
/// redemption has ended (after sending `end`) or the wallet has gone.
pub async fn pump(
    ledger: Arc<RedemptionLedger>,
    audit: Arc<ShareAudit>,
    rid: RedemptionId,
    from: u64,
    out: mpsc::Sender<Value>,
    timing: Timing,
) {
    // Subscribe before reading the tree, so nothing falls between.
    let mut events = audit.subscribe();
    let mut next = from;
    if !catch_up(&ledger, &audit, &rid, &mut next, &out, true).await {
        return;
    }
    let mut check = tokio::time::interval(timing.finish_check);
    check.tick().await;
    loop {
        if ledger.get(&rid).is_none_or(|r| r.is_finished()) {
            tokio::time::sleep(timing.end_grace).await;
            if !catch_up(&ledger, &audit, &rid, &mut next, &out, false).await {
                return;
            }
            let head = audit.head(&rid);
            let r = ledger.get(&rid);
            let _ = out
                .send(json!({
                    "type": "end",
                    "leaf_count": head.leaf_count,
                    "root": head.root.map(hex::encode),
                    "filled_tih": r.as_ref().map(|r| filled_tih(r.accumulated_hashes)),
                    "state": r.as_ref().map(|r| r.state.as_str()),
                }))
                .await;
            return;
        }
        tokio::select! {
            ev = events.recv() => match ev {
                Ok(e) if e.id != rid || e.leaf.seq < next => {}
                Ok(e) if e.leaf.seq == next => {
                    let filled = match e.accumulated_hashes {
                        Some(h) => filled_tih(h),
                        None => ledger
                            .get(&rid)
                            .map(|r| filled_tih(r.accumulated_hashes))
                            .unwrap_or_default(),
                    };
                    if out.send(share_json(&e, filled)).await.is_err() {
                        return;
                    }
                    next += 1;
                }
                // A gap (it fell behind): re-read from the tree.
                Ok(_) | Err(RecvError::Lagged(_)) => {
                    if !catch_up(&ledger, &audit, &rid, &mut next, &out, false).await {
                        return;
                    }
                }
                Err(RecvError::Closed) => return,
            },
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

    async fn recv(rx: &mut mpsc::Receiver<Value>) -> Value {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("a message")
            .expect("stream open")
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
        let task = tokio::spawn(pump(ledger.clone(), audit.clone(), rid(1), 1, tx, fast()));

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
    async fn a_finished_redemption_sends_everything_and_ends() {
        let (ledger, audit) = setup(1);
        for i in 0..(SHARES_PAGE_MAX as u32 + 2) {
            audit.append(rid(1), vec![(i % 200) as u8; 80], 0x1d00_ffff, i);
        }
        ledger.credit_share(&rid(1), 1e9).unwrap();
        let (tx, mut rx) = mpsc::channel(64);
        pump(ledger, audit, rid(1), 0, tx, fast()).await;
        let a = recv(&mut rx).await;
        assert_eq!(a["shares"].as_array().unwrap().len(), SHARES_PAGE_MAX);
        assert_eq!(a["more"], true);
        let b = recv(&mut rx).await;
        assert_eq!(b["from"], SHARES_PAGE_MAX);
        assert_eq!(b["shares"].as_array().unwrap().len(), 2);
        let end = recv(&mut rx).await;
        assert_eq!(end["type"], "end");
        assert_eq!(end["leaf_count"], SHARES_PAGE_MAX + 2);
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_lagging_stream_catches_up_from_the_tree() {
        let (ledger, audit) = setup(8);
        // Room for the first page only: the pump blocks while the
        // broadcast buffer overflows behind it.
        let (tx, mut rx) = mpsc::channel(1);
        let task = tokio::spawn(pump(ledger.clone(), audit.clone(), rid(1), 0, tx, fast()));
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
        pump(ledger.clone(), audit.clone(), rid(1), 0, tx, fast()).await;

        // Gone while waiting for shares.
        let (tx, mut rx) = mpsc::channel(1);
        let task = tokio::spawn(pump(ledger.clone(), audit.clone(), rid(1), 0, tx, fast()));
        recv(&mut rx).await;
        drop(rx);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();

        // Gone before a live share is sent.
        let (tx, mut rx) = mpsc::channel(1);
        let task = tokio::spawn(pump(ledger.clone(), audit.clone(), rid(1), 0, tx, fast()));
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
        pump(ledger, audit, rid(9), 0, tx, fast()).await;
        let first = recv(&mut rx).await;
        assert!(first["state"].is_null());
        assert_eq!(recv(&mut rx).await["type"], "end");
    }
}
