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
//! - Slice 1 covers the text flow: DM messages in, text and typing out.
//!   `send_approval`, `finish_approval` and `answer_callback` are slice 2
//!   (Discord buttons/interactions) and return an explicit error.
//! - Errors are fixed strings: no request body, no header, no transport text
//!   ever reaches a log line or an error message.

mod api;
mod gateway;
mod model;
mod render;

use std::sync::Arc;
use std::time::Duration;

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
}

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
            gateway::run_session(config.bot_token, url, tx).await;
        });
        Ok(Self {
            api,
            queue: Arc::new(Mutex::new(rx)),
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

    async fn send_approval(
        &self,
        _chat: ChatId,
        _prompt: &ApprovalPrompt,
    ) -> Result<MessageRef, ChatError> {
        Err(ChatError::Api(
            "discord approvals arrive with issue #32 slice 2".into(),
        ))
    }

    async fn finish_approval(&self, _message: MessageRef, _text: &str) -> Result<(), ChatError> {
        Err(ChatError::Api(
            "discord approvals arrive with issue #32 slice 2".into(),
        ))
    }

    async fn typing(&self, chat: ChatId) -> Result<(), ChatError> {
        self.api.typing(chat.0).await
    }

    async fn answer_callback(
        &self,
        _callback_id: &str,
        _text: Option<&str>,
    ) -> Result<(), ChatError> {
        Err(ChatError::Api(
            "discord approvals arrive with issue #32 slice 2".into(),
        ))
    }
}
