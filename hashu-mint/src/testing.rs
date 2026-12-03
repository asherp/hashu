//! Test support (feature `testing`): a fake Nostr relay on localhost.
//!
//! It speaks just enough NIP-01 for the daemon's publishers and
//! subscribers: `EVENT` is stored and answered with `OK` (or refused, see
//! [`FakeRelay::refuse`]), `REQ` gets the stored events that match and
//! `EOSE`, then stays live for new ones, and `CLOSE` ends a subscription.

use std::sync::{Arc, Mutex};

use futures::{SinkExt, StreamExt};
use nostr::filter::MatchEventOptions;
use nostr::{Event, Filter, JsonUtil};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

#[derive(Default)]
struct State {
    events: Vec<Event>,
    refuse: bool,
    subs: Vec<Sub>,
}

struct Sub {
    id: String,
    filters: Vec<Filter>,
    tx: mpsc::UnboundedSender<String>,
}

/// A relay at `ws://127.0.0.1:<port>`, alive while the test runs.
#[derive(Clone)]
pub struct FakeRelay {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl FakeRelay {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("ws://{}", listener.local_addr().expect("addr"));
        let state = Arc::new(Mutex::new(State::default()));
        let st = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let st = st.clone();
                tokio::spawn(async move {
                    if let Ok(ws) = tokio_tungstenite::accept_async(stream).await {
                        serve(ws, st).await;
                    }
                });
            }
        });
        Self { url, state }
    }

    /// Every event the relay holds, oldest first.
    pub fn events(&self) -> Vec<Event> {
        self.state.lock().unwrap().events.clone()
    }

    /// Refuse (or again accept) every `EVENT` from now on.
    pub fn refuse(&self, refuse: bool) {
        self.state.lock().unwrap().refuse = refuse;
    }

    /// Hold `event` as if someone had published it, and pass it to live
    /// subscriptions that match.
    pub fn insert(&self, event: Event) {
        store(&self.state, event);
    }
}

fn matches(filters: &[Filter], ev: &Event) -> bool {
    filters
        .iter()
        .any(|f| f.match_event(ev, MatchEventOptions::new()))
}

fn store(state: &Mutex<State>, event: Event) {
    let mut st = state.lock().unwrap();
    st.subs.retain(|s| {
        !matches(&s.filters, &event)
            || s.tx
                .send(
                    json!([
                        "EVENT",
                        s.id,
                        serde_json::to_value(&event).unwrap_or_default()
                    ])
                    .to_string(),
                )
                .is_ok()
    });
    st.events.push(event);
}

async fn serve<S>(ws: tokio_tungstenite::WebSocketStream<S>, state: Arc<Mutex<State>>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            if sink.send(Message::text(text)).await.is_err() {
                break;
            }
        }
    });
    while let Some(Ok(msg)) = stream.next().await {
        let Message::Text(text) = msg else { continue };
        let Ok(Value::Array(a)) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match a.first().and_then(Value::as_str) {
            Some("EVENT") => {
                let Some(ev) = a.get(1).and_then(|v| Event::from_json(v.to_string()).ok()) else {
                    continue;
                };
                let id = ev.id.to_hex();
                let refuse = state.lock().unwrap().refuse;
                if refuse {
                    let _ = tx.send(json!(["OK", id, false, "blocked: test"]).to_string());
                } else {
                    store(&state, ev);
                    let _ = tx.send(json!(["OK", id, true, ""]).to_string());
                }
            }
            Some("REQ") => {
                let id = a
                    .get(1)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let filters: Vec<Filter> = a[2..]
                    .iter()
                    .filter_map(|f| Filter::from_json(f.to_string()).ok())
                    .collect();
                let mut st = state.lock().unwrap();
                for ev in st.events.iter().filter(|e| matches(&filters, e)) {
                    let _ = tx.send(
                        json!(["EVENT", id, serde_json::to_value(ev).unwrap_or_default()])
                            .to_string(),
                    );
                }
                let _ = tx.send(json!(["EOSE", id]).to_string());
                st.subs.retain(|s| s.id != id || !s.tx.same_channel(&tx));
                st.subs.push(Sub {
                    id,
                    filters,
                    tx: tx.clone(),
                });
            }
            Some("CLOSE") => {
                let id = a.get(1).and_then(Value::as_str).unwrap_or_default();
                state
                    .lock()
                    .unwrap()
                    .subs
                    .retain(|s| s.id != id || !s.tx.same_channel(&tx));
            }
            _ => {}
        }
    }
    writer.abort();
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind};

    #[tokio::test]
    async fn stores_answers_and_streams_events() {
        let relay = FakeRelay::start().await;
        let keys = Keys::generate();
        let ev = EventBuilder::text_note("hi").sign_with_keys(&keys).unwrap();
        let out = crate::manifest::publish(&ev, std::slice::from_ref(&relay.url))
            .await
            .unwrap();
        assert_eq!(out.succeeded.len(), 1);
        assert_eq!(relay.events(), vec![ev.clone()]);

        let client = nostr_sdk::Client::default();
        client.add_read_relay(relay.url.as_str()).await.unwrap();
        client.connect().await;
        client
            .wait_for_connection(std::time::Duration::from_secs(5))
            .await;
        let got = client
            .fetch_events(
                Filter::new().kind(Kind::TextNote),
                std::time::Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(got.len(), 1);

        relay.refuse(true);
        let other = EventBuilder::text_note("no").sign_with_keys(&keys).unwrap();
        let out = crate::manifest::publish(&other, std::slice::from_ref(&relay.url))
            .await
            .unwrap();
        assert!(out.succeeded.is_empty());
        assert_eq!(relay.events().len(), 1);
    }
}
