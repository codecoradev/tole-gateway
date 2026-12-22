//! Discord gateway frames and event normalization.
//!
//! The gateway speaks one JSON frame per message. This module maps the frames
//! the adapter needs (Hello, Dispatch, Heartbeat, HeartbeatAck, Reconnect,
//! InvalidSession) to small typed values, and normalizes the two dispatch
//! events slice 1 handles (`READY` and `MESSAGE_CREATE`) into the
//! platform-neutral [`Inbound`] values of the channel seam (slice 2 adds
//! `INTERACTION_CREATE` button presses, shaped as callbacks). Everything else
//! is reported as "ignored".

use serde_json::Value;

use crate::channel::{ChatId, Inbound, MessageRef, UserId};

/// Gateway op codes the adapter uses (Discord gateway protocol).
mod op {
    pub(crate) const DISPATCH: u64 = 0;
    pub(crate) const HEARTBEAT: u64 = 1;
    pub(crate) const IDENTIFY: u64 = 2;
    pub(crate) const RESUME: u64 = 6;
    pub(crate) const RECONNECT: u64 = 7;
    pub(crate) const INVALID_SESSION: u64 = 9;
    pub(crate) const HELLO: u64 = 10;
    pub(crate) const HEARTBEAT_ACK: u64 = 11;
}

/// A parsed inbound gateway frame.
#[derive(Debug)]
pub(crate) enum Frame {
    /// op 10: the connection is open; heartbeat on this interval.
    Hello {
        /// Milliseconds between heartbeats.
        heartbeat_interval_ms: u64,
    },
    /// op 11: the server acknowledged the last heartbeat.
    HeartbeatAck,
    /// op 1: the server requests an immediate heartbeat.
    Heartbeat,
    /// op 0: one dispatched event.
    Dispatch {
        /// The event name (`READY`, `MESSAGE_CREATE`, ...).
        event: String,
        /// The event payload.
        data: Value,
        /// The sequence number this event carries (for resume).
        seq: Option<u64>,
    },
    /// op 7: reconnect soon.
    Reconnect,
    /// op 9: the session is invalid; `resumable` says try resume (true) or
    /// re-identify (false).
    InvalidSession {
        /// Whether the session can still be resumed.
        resumable: bool,
    },
}

impl Frame {
    /// Parse one gateway frame. An unknown `op` is ignored (the protocol
    /// grows; the adapter must not die on it).
    pub(crate) fn parse(text: &str) -> Option<Frame> {
        let v: Value = serde_json::from_str(text).ok()?;
        let op = v.get("op")?.as_u64()?;
        match op {
            op::HELLO => {
                let ms = v
                    .pointer("/d/heartbeat_interval")?
                    .as_u64()
                    .filter(|ms| *ms > 0)?;
                Some(Frame::Hello {
                    heartbeat_interval_ms: ms,
                })
            }
            op::HEARTBEAT_ACK => Some(Frame::HeartbeatAck),
            op::HEARTBEAT => Some(Frame::Heartbeat),
            op::RECONNECT => Some(Frame::Reconnect),
            op::INVALID_SESSION => Some(Frame::InvalidSession {
                resumable: v.get("d").and_then(Value::as_bool).unwrap_or(false),
            }),
            op::DISPATCH => Some(Frame::Dispatch {
                event: v.get("t")?.as_str()?.to_string(),
                data: v.get("d").cloned().unwrap_or(Value::Null),
                seq: v.get("s").and_then(Value::as_u64),
            }),
            _ => None,
        }
    }
}

/// The gateway intents the adapter asks for: DM dispatches (`DIRECT_MESSAGES`,
/// bit 12) and message content (`MESSAGE_CONTENT`, bit 15, a granted
/// privilege). Button presses in DMs need no intent bit.
pub(crate) const INTENTS: u64 = (1 << 12) | (1 << 15);

/// Build the identify payload. Intents cover direct messages and their
/// content; see [`INTENTS`].
pub(crate) fn identify(token: &str) -> Value {
    serde_json::json!({
        "op": op::IDENTIFY,
        "d": {
            "token": token,
            "intents": INTENTS,
            "properties": {
                "os": "linux",
                "browser": "tole-gateway",
                "device": "tole-gateway",
            },
        },
    })
}

/// Build the resume payload for a dropped connection.
pub(crate) fn resume(token: &str, session_id: &str, seq: u64) -> Value {
    serde_json::json!({
        "op": op::RESUME,
        "d": {
            "token": token,
            "session_id": session_id,
            "seq": seq,
        },
    })
}

/// Build one heartbeat frame carrying the last seen sequence.
pub(crate) fn heartbeat(seq: Option<u64>) -> Value {
    serde_json::json!({
        "op": op::HEARTBEAT,
        "d": seq.map(Value::from).unwrap_or(Value::Null),
    })
}

/// One normalized inbound event. `None` means "not for the app".
#[derive(Debug)]
pub(crate) enum Event {
    /// `READY`: the session is live.
    Ready {
        /// The session id, needed to resume after a reconnect.
        session_id: String,
    },
    /// A DM text message from a user.
    Message(Inbound),
    /// A press of one of our buttons (`INTERACTION_CREATE`, type 3). The
    /// type-6 callback must go out over REST within 3 s of the press.
    Interaction {
        /// The press, shaped like a Telegram callback query.
        inbound: Inbound,
        /// The interaction id (also the `callback_id` of `inbound`).
        interaction_id: String,
        /// The interaction token for the REST callback.
        token: String,
    },
    /// Anything the adapter does not handle (guild messages, bots, other
    /// events).
    Ignored(&'static str),
}

/// Normalize one dispatch event.
pub(crate) fn normalize_event(event: &str, data: &Value) -> Event {
    match event {
        "READY" => {
            let session_id = data
                .pointer("/session_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Event::Ready { session_id }
        }
        "MESSAGE_CREATE" => normalize_message(data),
        "INTERACTION_CREATE" => normalize_interaction(data),
        _ => Event::Ignored("event not handled"),
    }
}

/// Normalize one `INTERACTION_CREATE`. Only component presses (type 3) in
/// DMs are ours; the custom id is the button data of the prompt, passed to
/// the app verbatim like a Telegram `callback_data`.
fn normalize_interaction(data: &Value) -> Event {
    if data.pointer("/type").and_then(Value::as_u64) != Some(3) {
        return Event::Ignored("interaction is not a button press");
    }
    if data.get("guild_id").and_then(Value::as_str).is_some() {
        return Event::Ignored("guild interaction");
    }
    let read = |p: &str| data.pointer(p).and_then(Value::as_str).map(str::to_string);
    let Some(id) = read("/id").filter(|s| !s.is_empty()) else {
        return Event::Ignored("interaction has no id");
    };
    let Some(token) = read("/token").filter(|s| !s.is_empty()) else {
        return Event::Ignored("interaction has no token");
    };
    let Some(custom_id) = read("/data/custom_id").filter(|s| !s.is_empty()) else {
        return Event::Ignored("interaction has no custom id");
    };
    let channel_id = snowflake(data.pointer("/message/channel_id")).unwrap_or(0);
    let message_id = snowflake(data.pointer("/message/id")).unwrap_or(0);
    if channel_id == 0 || message_id == 0 {
        return Event::Ignored("interaction has no message");
    }
    // DM interactions carry `user`; guild ones nest it under `member`.
    let user_id = snowflake(data.pointer("/user/id"))
        .or_else(|| snowflake(data.pointer("/member/user/id")))
        .unwrap_or(0);
    if user_id == 0 {
        return Event::Ignored("interaction has no user");
    }
    let message = message_ref(channel_id, message_id);
    Event::Interaction {
        inbound: Inbound::Callback {
            chat: message.chat,
            user: UserId(user_id as i64),
            callback_id: id.clone(),
            data: custom_id,
            message: Some(message),
        },
        interaction_id: id,
        token,
    }
}

/// Normalize one `MESSAGE_CREATE`. Snowflakes are u64; the seam stores i64,
/// and every real snowflake fits i64, so the cast happens here, at the
/// adapter boundary. Discord spells snowflakes as JSON strings; a numeric
/// form is accepted too.
fn normalize_message(data: &Value) -> Event {
    // Guild messages are out of scope: DMs only (single user). A present
    // but null `guild_id` is how a DM payload spells "not a guild".
    if data.get("guild_id").and_then(Value::as_str).is_some() {
        return Event::Ignored("guild message");
    }
    let author = data.get("author").unwrap_or(&Value::Null);
    if author.get("bot").and_then(Value::as_bool).unwrap_or(false) {
        return Event::Ignored("bot message");
    }
    let text = match data.get("content").and_then(Value::as_str) {
        // Webhook/attachment-only messages carry no content to prompt with.
        Some(t) if !t.trim().is_empty() => t.to_string(),
        _ => return Event::Ignored("no text content"),
    };
    let channel_id = snowflake(data.get("channel_id")).unwrap_or(0);
    if channel_id == 0 {
        return Event::Ignored("no channel id");
    }
    let message_id = snowflake(data.get("id")).unwrap_or(0);
    if message_id == 0 {
        return Event::Ignored("no message id");
    }
    let user_id = snowflake(author.get("id")).unwrap_or(0);
    if user_id == 0 {
        return Event::Ignored("no author id");
    }
    // Message content in DMs carries the raw text; a leading `/` marks a
    // command, exactly like the Telegram side (the app strips suffixes).
    Event::Message(Inbound::Message {
        chat: ChatId(channel_id as i64),
        user: UserId(user_id as i64),
        text,
        message_id: message_id as i64,
    })
}

/// Read one snowflake field: a JSON string (Discord's form) or a number.
fn snowflake(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    v.as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| v.as_u64())
}

/// A `MessageRef` built from a channel id and a message id (slice 2 uses it
/// for approval prompts; slice 1 replies to inbound chats only).
#[allow(dead_code)]
pub(crate) fn message_ref(channel_id: u64, message_id: u64) -> MessageRef {
    MessageRef {
        chat: ChatId(channel_id as i64),
        message_id: message_id as i64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(op: u64, d: Value) -> String {
        json!({"op": op, "d": d, "t": null, "s": null}).to_string()
    }

    #[test]
    fn parses_hello_with_a_positive_interval() {
        let f = Frame::parse(&frame(
            10,
            json!({"heartbeat_interval": 41250, "_trace": []}),
        ))
        .expect("hello");
        assert!(matches!(
            f,
            Frame::Hello {
                heartbeat_interval_ms: 41250
            }
        ));
    }

    #[test]
    fn hello_without_an_interval_is_ignored() {
        assert!(Frame::parse(&frame(10, json!({}))).is_none());
        assert!(Frame::parse(&frame(10, json!({"heartbeat_interval": 0}))).is_none());
    }

    #[test]
    fn unknown_ops_are_ignored_not_fatal() {
        assert!(Frame::parse(&frame(13, json!({}))).is_none());
    }

    #[test]
    fn dispatch_carries_event_seq_and_data() {
        let text = json!({"op": 0, "t": "MESSAGE_CREATE", "s": 42, "d": {"x": 1}}).to_string();
        match Frame::parse(&text) {
            Some(Frame::Dispatch { event, seq, data }) => {
                assert_eq!(event, "MESSAGE_CREATE");
                assert_eq!(seq, Some(42));
                assert_eq!(data, json!({"x": 1}));
            }
            other => panic!("wrong frame: {other:?}"),
        }
    }

    #[test]
    fn invalid_session_reports_resumable() {
        let yes = Frame::parse(&frame(9, Value::Bool(true))).unwrap();
        let no = Frame::parse(&frame(9, Value::Bool(false))).unwrap();
        assert!(matches!(yes, Frame::InvalidSession { resumable: true }));
        assert!(matches!(no, Frame::InvalidSession { resumable: false }));
    }

    #[test]
    fn ready_carries_the_session_id() {
        let e = normalize_event("READY", &json!({"session_id": "s1", "user": {"id": "9"}}));
        assert!(matches!(e, Event::Ready { session_id } if session_id == "s1"));
    }

    #[test]
    fn dm_message_normalizes() {
        let data = json!({
            "channel_id": "123",
            "id": "456",
            "guild_id": null,
            "content": "/new please",
            "author": {"id": "789", "bot": false},
        });
        match normalize_event("MESSAGE_CREATE", &data) {
            Event::Message(Inbound::Message {
                chat,
                user,
                text,
                message_id,
            }) => {
                assert_eq!(chat, ChatId(123));
                assert_eq!(user, UserId(789));
                assert_eq!(text, "/new please");
                assert_eq!(message_id, 456);
            }
            other => panic!("wrong event: {other:?}"),
        }
    }

    #[test]
    fn guild_bot_and_empty_messages_are_ignored() {
        let mut guild = json!({
            "channel_id": "1", "id": "2", "content": "hi",
            "author": {"id": "3"}, "guild_id": "9",
        });
        assert!(matches!(
            normalize_event("MESSAGE_CREATE", &guild),
            Event::Ignored("guild message")
        ));
        guild.as_object_mut().unwrap().remove("guild_id");
        let mut bot = guild.clone();
        bot["author"]["bot"] = json!(true);
        assert!(matches!(
            normalize_event("MESSAGE_CREATE", &bot),
            Event::Ignored("bot message")
        ));
        bot["author"]["bot"] = json!(false);
        bot["content"] = json!("");
        assert!(matches!(
            normalize_event("MESSAGE_CREATE", &bot),
            Event::Ignored("no text content")
        ));
    }

    #[test]
    fn broken_frames_are_ignored() {
        for bad in [
            json!({"id": "1", "content": "x", "author": {"id": "2"}}), // no channel
            json!({"channel_id": "1", "content": "x", "author": {"id": "2"}}), // no id
            json!({"channel_id": "1", "id": "2", "content": "x", "author": {}}), // no author id
        ] {
            assert!(matches!(
                normalize_event("MESSAGE_CREATE", &bad),
                Event::Ignored(_)
            ));
        }
    }

    #[test]
    fn button_presses_normalize_to_callbacks_with_a_type6_ack() {
        let data = json!({
            "id": "int-1", "token": "tok-1", "type": 3, "application_id": "9",
            "data": {"custom_id": "a1b-2:y"},
            "message": {"id": "456", "channel_id": "123"},
            "user": {"id": "789"},
        });
        match normalize_event("INTERACTION_CREATE", &data) {
            Event::Interaction {
                inbound,
                interaction_id,
                token,
            } => {
                assert_eq!(
                    inbound,
                    Inbound::Callback {
                        chat: ChatId(123),
                        user: UserId(789),
                        callback_id: "int-1".into(),
                        data: "a1b-2:y".into(),
                        message: Some(message_ref(123, 456)),
                    }
                );
                assert_eq!(interaction_id, "int-1");
                assert_eq!(token, "tok-1");
            }
            other => panic!("wrong event: {other:?}"),
        }
    }

    #[test]
    fn other_interactions_and_broken_presses_are_ignored() {
        let press = json!({
            "id": "1", "token": "t", "type": 3,
            "data": {"custom_id": "x"},
            "message": {"id": "2", "channel_id": "3"},
            "user": {"id": "4"},
        });
        let mut v = press.clone();
        v["type"] = json!(2); // a slash command
        assert!(matches!(
            normalize_event("INTERACTION_CREATE", &v),
            Event::Ignored("interaction is not a button press")
        ));
        v["type"] = json!(3);
        v["guild_id"] = json!("9");
        assert!(matches!(
            normalize_event("INTERACTION_CREATE", &v),
            Event::Ignored("guild interaction")
        ));
        v.as_object_mut().unwrap().remove("guild_id");
        // Guild presses nest the user under `member`.
        v.as_object_mut().unwrap().remove("user");
        v["member"] = json!({"user": {"id": "4"}});
        assert!(matches!(
            normalize_event("INTERACTION_CREATE", &v),
            Event::Interaction { .. }
        ));
        for p in [
            "/id",
            "/token",
            "/data/custom_id",
            "/message/id",
            "/message/channel_id",
        ] {
            let mut bad = press.clone();
            *bad.pointer_mut(p).unwrap() = Value::Null;
            assert!(
                matches!(
                    normalize_event("INTERACTION_CREATE", &bad),
                    Event::Ignored(_)
                ),
                "{p}"
            );
        }
        let mut bad = press.clone();
        bad.as_object_mut().unwrap().remove("user");
        assert!(matches!(
            normalize_event("INTERACTION_CREATE", &bad),
            Event::Ignored("interaction has no user")
        ));
    }

    #[test]
    fn snowflake_casts_stay_positive() {
        let big = 9_000_000_000_000_000_000u64; // fits i64
        let data = json!({
            "channel_id": big.to_string(), "id": big.to_string(),
            "content": "x", "author": {"id": big.to_string()},
        });
        match normalize_event("MESSAGE_CREATE", &data) {
            Event::Message(Inbound::Message { chat, .. }) => assert!(chat.0 > 0),
            other => panic!("wrong event: {other:?}"),
        }
    }
}
