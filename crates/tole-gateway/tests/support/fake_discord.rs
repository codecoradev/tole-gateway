//! A fake Discord: a REST server plus a gateway websocket, both on loopback
//! ephemeral ports, for tests.
//!
//! Include it with `#[path = "support/fake_discord.rs"] mod fake_discord;`.
//!
//! ```ignore
//! let fake = FakeDiscord::start().await;
//! let adapter = DiscordAdapter::new(DiscordConfig {
//!     api_base: fake.rest_url(),
//!     bot_token: Secret::new(TOKEN),
//!     gateway_url: Some(fake.ws_url()),
//! })?;
//! fake.wait_connection().await;          // the adapter identified
//! fake.dispatch_message(100, 200, "hi", 300, 1); // queue + send a DM frame
//! let got = adapter.next().await?;       // the Inbound comes out
//! ```
//!
//! Gateway: every accepted connection gets a Hello (`heartbeat_interval`
//! 10 s), then whatever was queued (`dispatch_message`, `dispatch_ready`).
//! Client frames are recorded in `client_frames()`. `close_socket()`
//! terminates the current connection, which drives the adapter's reconnect
//! path (the next dispatch lands on the reconnected session).
//!
//! REST: `POST /channels/{id}/messages` records and answers an increasing
//! `{"id": "..."}` starting at 1000; `PATCH /channels/{id}/messages/{mid}`
//! records the body (`edits()`); `POST /interactions/{id}/{token}/callback`
//! records the type-6 ack (`callbacks()`); `POST /channels/{id}/typing`
//! answers 204; `rate_limit_once(secs)` answers the next request with 429 +
//! `Retry-After`. `sent_messages()` returns `(channel_id, body)` pairs.

#![allow(dead_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{patch, post};
use axum::Json;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;

#[derive(Default)]
struct RestInner {
    sent: Vec<(i64, Value)>,
    typing: Vec<i64>,
    next_message_id: u64,
    /// `(channel_id, message_id, body)` of every message edit (PATCH).
    edits: Vec<(i64, i64, Value)>,
    /// `(interaction_id, token, body)` of every interaction callback.
    callbacks: Vec<(String, String, Value)>,
    /// One entry per upcoming REST request: `Some` answers with that
    /// failure, `None` lets the request through.
    fail: Vec<Option<(u16, u64)>>,
}

struct Shared {
    rest: Mutex<RestInner>,
    /// Frames the adapter sent, across every connection.
    client_frames: Mutex<Vec<Value>>,
    /// Dispatch frames pending for the current connection; the connection's
    /// writer task drains this whenever it is notified.
    dispatches: Mutex<Vec<Value>>,
    /// Wakes the writer task when new dispatches are queued.
    dispatch_notify: tokio::sync::Notify,
    /// How many gateway connections the adapter has opened.
    connections: AtomicU64,
    /// Set to force-close the current connection once.
    close: Mutex<bool>,
}

/// The fake server handle.
pub struct FakeDiscord {
    rest_url: String,
    ws_url: String,
    shared: Arc<Shared>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for FakeDiscord {
    fn drop(&mut self) {
        for t in self.tasks.drain(..) {
            t.abort();
        }
    }
}

impl FakeDiscord {
    /// Start both servers on ephemeral loopback ports.
    pub async fn start() -> FakeDiscord {
        let shared = Arc::new(Shared {
            rest: Mutex::new(RestInner {
                next_message_id: 1000,
                ..Default::default()
            }),
            client_frames: Mutex::new(Vec::new()),
            dispatches: Mutex::new(Vec::new()),
            dispatch_notify: tokio::sync::Notify::new(),
            connections: AtomicU64::new(0),
            close: Mutex::new(false),
        });
        // REST server.
        let rest_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind rest");
        let rest_url = format!("http://{}", rest_listener.local_addr().expect("addr"));
        let rest_handle = tokio::spawn(rest_loop(Arc::clone(&shared), rest_listener));
        // Gateway websocket server.
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
        let ws_url = format!("ws://{}", ws_listener.local_addr().expect("addr"));
        let ws_handle = tokio::spawn(ws_loop(Arc::clone(&shared), ws_listener));
        FakeDiscord {
            rest_url,
            ws_url,
            shared,
            tasks: vec![rest_handle, ws_handle],
        }
    }

    /// The REST API base URL to configure the adapter with.
    pub fn rest_url(&self) -> String {
        self.rest_url.clone()
    }

    /// The gateway websocket URL to configure the adapter with.
    pub fn ws_url(&self) -> String {
        self.ws_url.clone()
    }

    /// Wait until the adapter has opened `at_least` gateway connections.
    pub async fn wait_connection(&self, at_least: u64) {
        tokio::time::timeout(Duration::from_secs(8), async {
            while self.shared.connections.load(Ordering::SeqCst) < at_least {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the adapter did not open the expected gateway connections");
    }

    /// Queue a READY dispatch (a fresh identify), sent right after Hello.
    pub fn dispatch_ready(&self, session_id: &str, seq: u64) {
        self.shared.dispatches.lock().unwrap().push(json!({
            "op": 0, "t": "READY", "s": seq, "d": {"session_id": session_id},
        }));
        self.shared.dispatch_notify.notify_one();
    }

    /// Queue a DM `MESSAGE_CREATE` dispatch.
    pub fn dispatch_message(&self, channel: i64, user: i64, text: &str, message_id: i64, seq: u64) {
        self.shared.dispatches.lock().unwrap().push(json!({
            "op": 0, "t": "MESSAGE_CREATE", "s": seq,
            "d": {
                "channel_id": channel.to_string(),
                "id": message_id.to_string(),
                "content": text,
                "author": {"id": user.to_string(), "bot": false},
            },
        }));
        self.shared.dispatch_notify.notify_one();
    }

    /// Queue a guild message frame (the adapter must drop it).
    pub fn dispatch_guild_message(&self, channel: i64, user: i64, seq: u64) {
        self.shared.dispatches.lock().unwrap().push(json!({
            "op": 0, "t": "MESSAGE_CREATE", "s": seq,
            "d": {
                "channel_id": channel.to_string(),
                "id": format!("{seq}"),
                "guild_id": "999",
                "content": "guild text",
                "author": {"id": user.to_string(), "bot": false},
            },
        }));
        self.shared.dispatch_notify.notify_one();
    }

    /// Queue a bot-authored DM frame (the adapter must drop it).
    pub fn dispatch_bot_message(&self, channel: i64, seq: u64) {
        self.shared.dispatches.lock().unwrap().push(json!({
            "op": 0, "t": "MESSAGE_CREATE", "s": seq,
            "d": {
                "channel_id": channel.to_string(),
                "id": format!("{seq}"),
                "content": "from a bot",
                "author": {"id": "5", "bot": true},
            },
        }));
        self.shared.dispatch_notify.notify_one();
    }

    /// Queue a DM frame with blank content (the adapter must drop it).
    pub fn dispatch_empty_message(&self, channel: i64, seq: u64) {
        self.shared.dispatches.lock().unwrap().push(json!({
            "op": 0, "t": "MESSAGE_CREATE", "s": seq,
            "d": {
                "channel_id": channel.to_string(),
                "id": format!("{seq}"),
                "content": "   ",
                "author": {"id": "200", "bot": false},
            },
        }));
        self.shared.dispatch_notify.notify_one();
    }

    /// Queue a button press: an `INTERACTION_CREATE` (type 3) on the DM
    /// message `message_id` in `channel`, by `user`, with `custom_id`.
    pub fn dispatch_interaction(
        &self,
        channel: i64,
        user: i64,
        message_id: i64,
        custom_id: &str,
        interaction_id: &str,
        seq: u64,
    ) {
        self.shared.dispatches.lock().unwrap().push(json!({
            "op": 0, "t": "INTERACTION_CREATE", "s": seq,
            "d": {
                "id": interaction_id, "token": format!("tok-{interaction_id}"),
                "type": 3, "application_id": "9",
                "data": {"custom_id": custom_id},
                "message": {"id": message_id.to_string(), "channel_id": channel.to_string()},
                "user": {"id": user.to_string()},
            },
        }));
        self.shared.dispatch_notify.notify_one();
    }

    /// Every frame the adapter sent, in order, parsed as JSON.
    pub fn client_frames(&self) -> Vec<Value> {
        self.shared.client_frames.lock().unwrap().clone()
    }

    /// Force-close the current gateway connection once.
    pub fn close_socket(&self) {
        *self.shared.close.lock().unwrap() = true;
    }

    /// `(channel_id, body)` of every REST message send.
    pub fn sent_messages(&self) -> Vec<(i64, Value)> {
        self.shared.rest.lock().unwrap().sent.clone()
    }

    /// `(channel_id, message_id, body)` of every message edit (PATCH).
    pub fn edits(&self) -> Vec<(i64, i64, Value)> {
        self.shared.rest.lock().unwrap().edits.clone()
    }

    /// `(interaction_id, token, body)` of every interaction callback.
    pub fn callbacks(&self) -> Vec<(String, String, Value)> {
        self.shared.rest.lock().unwrap().callbacks.clone()
    }

    /// Every channel id a typing indicator was posted to.
    pub fn typing(&self) -> Vec<i64> {
        self.shared.rest.lock().unwrap().typing.clone()
    }

    /// Answer the next REST request with 429 + `Retry-After` (once).
    pub fn rate_limit_once(&self, secs: u64) {
        self.shared
            .rest
            .lock()
            .unwrap()
            .fail
            .push(Some((429, secs)));
    }
}

async fn rest_loop(shared: Arc<Shared>, listener: TcpListener) {
    let app = Router::new()
        .route("/channels/{id}/messages", post(send_message))
        .route("/channels/{id}/messages/{mid}", patch(edit_message))
        .route(
            "/interactions/{id}/{token}/callback",
            post(interaction_callback),
        )
        .route("/channels/{id}/typing", post(typing))
        .with_state(shared);
    axum::serve(listener, app).await.expect("rest serve");
}

async fn edit_message(
    State(shared): State<Arc<Shared>>,
    AxumPath((id, mid)): AxumPath<(i64, i64)>,
    body: axum::body::Bytes,
) -> Response {
    if let Some((status, retry)) = shared.rest.lock().unwrap().fail.pop_front_or_default() {
        return rate_limited(status, retry);
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    shared.rest.lock().unwrap().edits.push((id, mid, body));
    Json(json!({"id": mid.to_string()})).into_response()
}

async fn interaction_callback(
    State(shared): State<Arc<Shared>>,
    AxumPath((id, token)): AxumPath<(String, String)>,
    body: axum::body::Bytes,
) -> Response {
    if let Some((status, retry)) = shared.rest.lock().unwrap().fail.pop_front_or_default() {
        return rate_limited(status, retry);
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    shared
        .rest
        .lock()
        .unwrap()
        .callbacks
        .push((id, token, body));
    StatusCode::NO_CONTENT.into_response()
}

fn rate_limited(status: u16, retry: u64) -> Response {
    let mut r = (StatusCode::from_u16(status).unwrap(), "too many").into_response();
    r.headers_mut()
        .insert(header::RETRY_AFTER, retry.to_string().parse().unwrap());
    r
}

async fn send_message(
    State(shared): State<Arc<Shared>>,
    AxumPath(id): AxumPath<i64>,
    body: axum::body::Bytes,
) -> Response {
    if let Some((status, retry)) = shared.rest.lock().unwrap().fail.pop_front_or_default() {
        let mut r = (StatusCode::from_u16(status).unwrap(), "too many").into_response();
        r.headers_mut()
            .insert(header::RETRY_AFTER, retry.to_string().parse().unwrap());
        return r;
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let next = {
        let mut rest = shared.rest.lock().unwrap();
        rest.sent.push((id, body.clone()));
        let next = rest.next_message_id;
        rest.next_message_id += 1;
        next
    };
    Json(json!({"id": next.to_string(), "channel_id": id.to_string()})).into_response()
}

async fn typing(State(shared): State<Arc<Shared>>, AxumPath(id): AxumPath<i64>) -> Response {
    if let Some((status, retry)) = shared.rest.lock().unwrap().fail.pop_front_or_default() {
        let mut r = (StatusCode::from_u16(status).unwrap(), "too many").into_response();
        r.headers_mut()
            .insert(header::RETRY_AFTER, retry.to_string().parse().unwrap());
        return r;
    }
    shared.rest.lock().unwrap().typing.push(id);
    StatusCode::NO_CONTENT.into_response()
}

trait PopFrontOrDefault {
    fn pop_front_or_default(&mut self) -> Option<(u16, u64)>;
}

impl PopFrontOrDefault for Vec<Option<(u16, u64)>> {
    fn pop_front_or_default(&mut self) -> Option<(u16, u64)> {
        let first = self.first().cloned().flatten();
        if !self.is_empty() {
            self.remove(0);
        }
        first
    }
}

async fn ws_loop(shared: Arc<Shared>, listener: TcpListener) {
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => return,
        };
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            shared.connections.fetch_add(1, Ordering::SeqCst);
            let ws = tokio_tungstenite::accept_async(stream).await;
            let Ok(ws) = ws else { return };
            let (mut sink, mut stream) = ws.split();
            // Hello first: a generous heartbeat interval keeps tests calm.
            let hello = json!({"op": 10, "d": {"heartbeat_interval": 10_000}});
            if sink
                .send(WsMessage::Text(hello.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
            // Drain queued dispatches forever: frames pushed after the
            // connection was established flow too (a test dispatches while
            // the session is live, or between reconnects).
            loop {
                let pending: Vec<Value> = {
                    let mut d = shared.dispatches.lock().unwrap();
                    std::mem::take(&mut *d)
                };
                for frame in pending {
                    if sink
                        .send(WsMessage::Text(frame.to_string().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                // Read the client's frames concurrently with the sends: a
                // closed socket ends both loops.
                tokio::select! {
                    msg = stream.next() => {
                        match msg {
                            Some(Ok(WsMessage::Text(t))) => {
                                if let Ok(v) = serde_json::from_str::<Value>(&t) {
                                    shared.client_frames.lock().unwrap().push(v);
                                }
                            }
                            Some(Ok(_)) => {}
                            _ => return,
                        }
                    }
                    _ = shared.dispatch_notify.notified() => {}
                    _ = close_signal(&shared) => return,
                }
            }
        });
    }
}

/// Resolves when the close flag is set; resets it (one forced close). The
/// guard is never held across an await (std MutexGuard is not Send).
async fn close_signal(shared: &Shared) {
    loop {
        {
            let mut flag = shared.close.lock().unwrap();
            if *flag {
                *flag = false;
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
