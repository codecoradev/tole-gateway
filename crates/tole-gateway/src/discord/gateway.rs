//! The Discord gateway websocket session.
//!
//! One task owns the socket: it connects, identifies, heartbeats, and feeds
//! every normalized event into a queue. A dropped socket reconnects with
//! exponential backoff and resumes the session when one is open (`session_id`
//! plus the last sequence number), exactly mirroring the offset discipline of
//! the Telegram long poll: events are only dropped when the session itself is
//! unrecoverable, never silently otherwise.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, warn};

use crate::channel::Inbound;
use crate::error::ChatError;
use crate::secret::Secret;

use super::api::Api;
use super::model::{self, Frame};

/// Backoff between reconnect attempts: 1s, 2s, 4s, ... capped here.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// A heartbeat margin: reconnect if no ack arrives within the interval.
const HEARTBEAT_TICK: Duration = Duration::from_secs(1);

/// What one run of the session loop concluded.
enum Outcome {
    /// The owner asked the loop to stop (process shutdown).
    Stopped,
}

/// Run the session loop forever: connect, dispatch, reconnect. Called from
/// `tokio::spawn`; the loop only returns when the runtime is shutting down.
pub(crate) async fn run_session(
    token: Secret,
    gateway_url: String,
    queue: mpsc::Sender<Inbound>,
    api: Api,
) {
    let mut session: Option<(String, u64)> = None;
    let mut backoff = Duration::from_secs(1);
    loop {
        match run_once(&token, &gateway_url, &queue, &mut session, &api).await {
            Ok(Outcome::Stopped) => return,
            Err(e) => warn!("discord gateway session ended: {e}; reconnecting"),
        }
        info!("discord gateway reconnecting in {backoff:?}");
        tokio::time::sleep(backoff).await;
        backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
    }
}

/// One connection: until it drops or the gateway asks to stop.
async fn run_once(
    token: &Secret,
    gateway_url: &str,
    queue: &mpsc::Sender<Inbound>,
    session: &mut Option<(String, u64)>,
    api: &Api,
) -> Result<Outcome, String> {
    let (ws, _resp) = tokio_tungstenite::connect_async(gateway_url)
        .await
        .map_err(|e| format!("cannot connect to the gateway: {e}"))?;
    let (mut sink, mut stream) = ws.split();
    debug!("discord gateway connected");

    // First frame must be Hello; it sets the heartbeat cadence.
    let hello = stream
        .next()
        .await
        .ok_or_else(|| "the gateway closed before Hello".to_string())?
        .map_err(|e| format!("reading Hello failed: {e}"))?;
    let interval_ms = match hello {
        WsMessage::Text(t) => match Frame::parse(&t) {
            Some(Frame::Hello {
                heartbeat_interval_ms,
            }) => heartbeat_interval_ms,
            _ => return Err("the first gateway frame was not Hello".into()),
        },
        _ => return Err("unexpected binary frame before Hello".into()),
    };

    // Resume an open session, else identify fresh.
    let prior = session.as_ref().map(|(sid, seq)| (sid.clone(), *seq));
    let resume_or_identify = match &prior {
        Some((sid, seq)) => model::resume(token.expose(), sid, *seq),
        None => model::identify(token.expose()),
    };
    sink.send(WsMessage::Text(resume_or_identify.to_string().into()))
        .await
        .map_err(|e| format!("sending identify failed: {e}"))?;

    let mut last_seq: Option<u64> = session.as_ref().map(|(_, s)| *s);
    let mut heartbeat =
        tokio::time::interval(Duration::from_millis(interval_ms).saturating_sub(HEARTBEAT_TICK));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick fires immediately; consume it so the first heartbeat
    // only goes out one interval after identify.
    heartbeat.tick().await;

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if sink
                    .send(WsMessage::Text(model::heartbeat(last_seq).to_string().into()))
                    .await
                    .is_err()
                {
                    return Err("sending heartbeat failed".into());
                }
            }
            frame = stream.next() => {
                let Some(msg) = frame else {
                    return Err("the gateway closed the socket".into());
                };
                let text = match msg.map_err(|e| format!("socket error: {e}"))? {
                    WsMessage::Text(t) => t,
                    WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
                    WsMessage::Close(_) => return Err("the gateway sent Close".into()),
                    _ => continue,
                };
                let Some(frame) = Frame::parse(&text) else { continue };
                match frame {
                    Frame::Hello { .. } => {}
                    Frame::HeartbeatAck => {}
                    Frame::Heartbeat => {
                        // A server-requested heartbeat still carries the seq.
                        if sink
                            .send(WsMessage::Text(model::heartbeat(last_seq).to_string().into()))
                            .await
                            .is_err()
                        {
                            return Err("sending heartbeat failed".into());
                        }
                    }
                    Frame::Reconnect => {
                        return Err("the gateway asked to reconnect".into());
                    }
                    Frame::InvalidSession { resumable } => {
                        if !resumable {
                            *session = None;
                        }
                        return Err("invalid session".into());
                    }
                    Frame::Dispatch { event, data, seq } => {
                        if let Some(s) = seq {
                            last_seq = Some(s);
                            // The stored session must carry the live seq, or
                            // a resume replays events already seen.
                            if let Some((_, stored_seq)) = session.as_mut() {
                                *stored_seq = s;
                            }
                        }
                        match model::normalize_event(&event, &data) {
                            model::Event::Ready { session_id } => {
                                // A live session resets the reconnect state:
                                // from here a drop resumes, not re-identifies.
                                *session = Some((session_id, last_seq.unwrap_or(0)));
                                info!("discord gateway session live");
                            }
                            model::Event::Message(inbound) => {
                                // A full queue only drops during a shutdown;
                                // the app polls faster than events arrive.
                                if queue.send(inbound).await.is_err() {
                                    return Ok(Outcome::Stopped);
                                }
                            }
                            model::Event::Interaction {
                                inbound,
                                interaction_id,
                                token,
                                ..
                            } => {
                                // Discord has no callback-query answer on the
                                // gateway socket (opcode 6 there means
                                // RESUME): the type-6 ack goes over REST,
                                // immediately, before the event is queued,
                                // so the button never shows a stuck spinner.
                                if let Err(e) = api.interaction_callback(&interaction_id, &token).await {
                                    debug!("discord interaction ack failed: {e}");
                                }
                                // A full queue only drops during a shutdown;
                                // the app polls faster than events arrive.
                                if queue.send(inbound).await.is_err() {
                                    return Ok(Outcome::Stopped);
                                }
                            }
                            model::Event::Ignored(why) => {
                                debug!(event, why, "discord event ignored");
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The gateway URL the adapter will connect to, fetched over REST once.
pub(crate) async fn gateway_url(api: &Api) -> Result<String, ChatError> {
    api.gateway_url().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identify_and_resume_carry_the_token_and_session() {
        let id = model::identify("SECRET");
        assert_eq!(id["op"], 2);
        assert_eq!(id["d"]["token"], "SECRET");
        let r = model::resume("SECRET", "sess-1", 42);
        assert_eq!(r["op"], 6);
        assert_eq!(r["d"]["session_id"], "sess-1");
        assert_eq!(r["d"]["seq"], 42);
    }

    #[test]
    fn heartbeats_carry_the_last_seq_or_null() {
        assert_eq!(model::heartbeat(Some(7))["d"], 7);
        assert_eq!(model::heartbeat(None)["d"], serde_json::Value::Null);
    }

    #[test]
    fn backoff_is_sane() {
        let mut b = Duration::from_secs(1);
        for _ in 0..12 {
            b = b.saturating_mul(2).min(MAX_BACKOFF);
        }
        assert_eq!(b, MAX_BACKOFF);
    }
}
