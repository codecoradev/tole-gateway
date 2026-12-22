//! Discord adapter (issue #32, slice 1).
//!
//! Contract:
//!
//! - A thin Discord client: the REST API (`/users/@me/channels`,
//!   `/channels/{id}/messages`, `/channels/{id}/typing`, `/gateway/bot`) with
//!   the token in the `Authorization` header, and one gateway websocket
//!   connection (identify, heartbeat, resume) run by a background task.
//! - Implements [`crate::channel::ChatSource`] (the ws task feeds a queue;
//!   `next` awaits it) and [`crate::channel::ChatPort`]. The channel id is
//!   the chat id, matching Discord's DM model.
//! - Text is plain, no markdown: tool output would break escape-based
//!   rendering (the same reasoning as the Telegram side). Messages split on
//!   the 2000 character limit at line or word boundaries.
//! - Slice 2 covers approvals: a prompt is one message with an Approve /
//!   Deny button row whose custom ids are the button data of the app (the
//!   same opaque tokens as on Telegram). A press arrives as an
//!   `INTERACTION_CREATE`, is acknowledged with a type-6 REST callback
//!   (`DEFERRED_UPDATE_MESSAGE`) at once, and reaches the app as a
//!   callback. `finish_approval` edits the prompt message (buttons
//!   stripped); `answer_callback` edits the message with the ack text
//!   because Discord has no callback-answer API.
//! - Errors are fixed strings: no request body, no header, no transport text
//!   ever reaches a log line or an error message.

mod api;
mod gateway;
mod model;
mod render;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};

use crate::channel::{ApprovalPrompt, ChatId, ChatPort, ChatSource, Inbound, MessageRef};
use crate::error::ChatError;
use crate::secret::Secret;

use api::Api;

/// Everything [`DiscordAdapter`] needs.
#[derive(Debug, Clone)]
pub struct DiscordConfig {
    /// REST API base URL, `https://discord.com/api/v10` outside tests.
    pub api_base: String,
    /// The bot token.
    pub bot_token: Secret,
    /// Gateway websocket URL override; `None` fetches `/gateway/bot`.
    pub gateway_url: Option<String>,
}

/// The Discord adapter: one gateway-websocket task feeding inbound events,
/// plus a REST client for outbound messages. Cloning shares the queue.
#[derive(Clone)]
pub struct DiscordAdapter {
    api: Api,
    /// The gateway task writes here; [`ChatSource::next`] reads. A mutex
    /// because the receiver needs mutable access and clones share it.
    queue: Arc<Mutex<mpsc::Receiver<Inbound>>>,
    /// Approval prompts sent and not yet finished: the app's button data
    /// (the custom id of the pressed button) to the message carrying it.
    /// The gateway never caches an approval decision, only the message to
    /// edit, so the acknowledgement of an unknown press can find nothing
    /// and is simply dropped.
    approvals: Arc<Mutex<HashMap<String, MessageRef>>>,
}

/// Discord's cap on a button `custom_id`, in bytes.
const MAX_CUSTOM_ID: usize = 100;

// Hand-written so nothing that could hold the token is ever printed.
impl std::fmt::Debug for DiscordAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DiscordAdapter { .. }")
    }
}

/// Longest wait honoured when Discord answers 429 on an outbound call.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);

impl DiscordAdapter {
    /// Build the adapter and start the gateway task. The REST base may point
    /// at loopback in tests (proxy bypass applies, mirroring Telegram).
    pub fn new(config: DiscordConfig) -> Result<Self, ChatError> {
        let api = Api::new(&config.api_base, config.bot_token.clone())?;
        let (tx, rx) = mpsc::channel(64);
        let ws_api = api.clone();
        let url = config.gateway_url;
        tokio::spawn(async move {
            // Resolve the gateway URL when no override is configured; a
            // failure here loops with the same backoff as a socket error.
            let url = match url {
                Some(u) => u,
                None => match gateway::gateway_url(&ws_api).await {
                    Ok(u) => u,
                    Err(e) => {
                        tracing::warn!("cannot fetch the discord gateway url: {e}; retrying");
                        loop {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            if let Ok(u) = gateway::gateway_url(&ws_api).await {
                                break u;
                            }
                        }
                    }
                },
            };
            gateway::run_session(config.bot_token, url, tx, ws_api).await;
        });
        Ok(Self {
            api,
            queue: Arc::new(Mutex::new(rx)),
            approvals: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    async fn send_one(&self, chat: ChatId, text: &str) -> Result<MessageRef, ChatError> {
        let message_id = self.api.send_message(chat.0, text).await?;
        Ok(MessageRef { chat, message_id })
    }

    /// Send one part. On a rate limit, wait the requested time (at most
    /// [`MAX_RETRY_WAIT`]) and try that same part once more.
    async fn send_part_retrying(&self, chat: ChatId, part: &str) -> Result<MessageRef, ChatError> {
        match self.send_one(chat, part).await {
            Err(ChatError::RateLimited { retry_after_secs }) => {
                tokio::time::sleep(Duration::from_secs(retry_after_secs).min(MAX_RETRY_WAIT)).await;
                self.send_one(chat, part).await
            }
            other => other,
        }
    }

    async fn send_parts(&self, chat: ChatId, text: &str) -> Result<MessageRef, ChatError> {
        let parts = render::split_message(text);
        let mut sent: Option<MessageRef> = None;
        for part in parts.iter() {
            // Parts already sent are never resent by the caller; a failure
            // mid-sequence stops the sequence.
            sent = Some(self.send_part_retrying(chat, part).await?);
        }
        sent.ok_or_else(|| ChatError::Decode("nothing was sent".into()))
    }
}

impl ChatSource for DiscordAdapter {
    async fn next(&self) -> Result<Vec<Inbound>, ChatError> {
        // One event per batch: the websocket delivers them as they happen,
        // and the app treats a batch as an unordered set.
        let mut rx = self.queue.lock().await;
        let inbound = rx
            .recv()
            .await
            .ok_or_else(|| ChatError::Transport("the gateway task stopped".into()))?;
        Ok(vec![inbound])
    }
}

impl ChatPort for DiscordAdapter {
    async fn send_text(&self, chat: ChatId, text: &str) -> Result<MessageRef, ChatError> {
        self.send_parts(chat, text).await
    }

    /// One message with the prompt text and one Approve/Deny button row.
    /// The custom id IS the app's button data (the same opaque token
    /// Telegram would carry), so the app resolves the press through its own
    /// table; the adapter never learns the approval id.
    async fn send_approval(
        &self,
        chat: ChatId,
        prompt: &ApprovalPrompt,
    ) -> Result<MessageRef, ChatError> {
        let body = approval_body(&prompt.text, &prompt.buttons)?;
        let message_id = self.api.post_message_body(chat.0, &body).await?;
        let message = MessageRef { chat, message_id };
        // Remember which message carries each button data, so a press can
        // be acknowledged on that message (Discord has no callback answer).
        let mut approvals = self.approvals.lock().await;
        for row in &prompt.buttons {
            for b in row {
                approvals.insert(b.data.clone(), message);
            }
        }
        Ok(message)
    }

    /// Edits the approval message in place and removes its buttons. The
    /// edit is ONE message (like Telegram): text over the limit is cut at a
    /// char boundary and ends with an ellipsis.
    async fn finish_approval(&self, message: MessageRef, text: &str) -> Result<(), ChatError> {
        let text = if text.trim().is_empty() {
            "(empty message)".to_string()
        } else {
            render::truncate_one(text)
        };
        self.api
            .edit_message(
                message.chat.0,
                message.message_id,
                &json!({ "content": text, "components": [] }),
            )
            .await?;
        // The prompt is closed: a late press of its buttons has nothing to
        // acknowledge and is dropped by the app anyway.
        self.approvals.lock().await.retain(|_, m| *m != message);
        Ok(())
    }

    async fn typing(&self, chat: ChatId) -> Result<(), ChatError> {
        self.api.typing(chat.0).await
    }

    /// Discord has no callback-answer API: the type-6 ack already went out
    /// when the press arrived (see the gateway task), so the notice is
    /// shown by editing the message that carries the button. A press on an
    /// unknown or expired button finds no message and is ignored, not an
    /// error (the app has already told the user).
    async fn answer_callback(
        &self,
        callback_id: &str,
        text: Option<&str>,
    ) -> Result<(), ChatError> {
        let Some(text) = text else { return Ok(()) };
        let message = self.approvals.lock().await.get(callback_id).copied();
        let Some(message) = message else {
            return Ok(());
        };
        self.api
            .edit_message(
                message.chat.0,
                message.message_id,
                &json!({ "content": render::truncate_one(text) }),
            )
            .await
    }
}

/// The message body of an approval prompt: text plus one action row per
/// prompt row. Discord caps a `custom_id` at [`MAX_CUSTOM_ID`] bytes; the
/// adapter rejects longer data instead of truncating it (mirrors Telegram's
/// 64-byte rule).
fn approval_body(text: &str, rows: &[Vec<crate::channel::Button>]) -> Result<Value, ChatError> {
    if rows.iter().all(Vec::is_empty) {
        return Err(ChatError::Api(
            "an approval prompt needs at least one button".into(),
        ));
    }
    let mut components = Vec::new();
    for row in rows {
        let mut out = Vec::new();
        for b in row {
            if b.data.is_empty() || b.data.len() > MAX_CUSTOM_ID {
                return Err(ChatError::Api(format!(
                    "button data must be 1 to {MAX_CUSTOM_ID} bytes, got {}",
                    b.data.len()
                )));
            }
            // Green for the allow button, red for deny: the colour follows
            // the label the app gives (Allow / Deny).
            let style = if b.label.eq_ignore_ascii_case("allow") {
                3
            } else {
                4
            };
            out.push(json!({
                "type": 2, "style": style, "label": b.label, "custom_id": b.data,
            }));
        }
        components.push(json!({ "type": 1, "components": out }));
    }
    Ok(json!({
        "content": render::truncate_one(text),
        "components": components,
    }))
}
