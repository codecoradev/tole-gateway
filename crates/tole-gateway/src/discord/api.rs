//! The Discord REST API client and the error mapping.
//!
//! Unlike the Telegram Bot API, Discord never puts the token in a URL: it
//! rides the `Authorization` header. Still, every error that leaves this
//! module is built from fixed strings — request bodies, headers and raw
//! transport text never reach a log line or an error message.

use std::time::Duration;

use serde_json::Value;

use crate::error::ChatError;
use crate::secret::Secret;

/// Timeout for every request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// A thin Discord REST client. Not `Debug` on purpose.
#[derive(Clone)]
pub(crate) struct Api {
    client: reqwest::Client,
    /// `{api_base}`; secret-bearing headers are attached per request.
    api_base: String,
    token: Secret,
}

/// True when the base URL points at this machine; such calls must bypass any
/// proxy configured in the environment.
pub(crate) fn is_loopback(api_base: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(api_base) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

impl Api {
    pub(crate) fn new(api_base: &str, token: Secret) -> Result<Self, ChatError> {
        let mut builder = reqwest::Client::builder().timeout(REQUEST_TIMEOUT);
        if is_loopback(api_base) {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|_| ChatError::Transport("http client failed to build".into()))?;
        Ok(Self {
            client,
            api_base: api_base.trim_end_matches('/').to_string(),
            token,
        })
    }

    /// One authenticated JSON request; returns the response body (raw).
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Vec<u8>), ChatError> {
        let url = format!("{}{}", self.api_base, path);
        let mut req = self
            .client
            .request(method, url)
            .header("Authorization", format!("Bot {}", self.token.expose()))
            .header("User-Agent", "tole-gateway");
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req
            .send()
            .await
            .map_err(|_| ChatError::Transport("the request failed".into()))?;
        let status = resp.status().as_u16();
        if status == 429 {
            // The retry hint is a float in seconds, in the body and the
            // header; take the header first, the body as a fallback.
            let retry_after = resp
                .headers()
                .get("Retry-After")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<f64>().ok())
                .map(|s| s.ceil() as u64)
                .unwrap_or(1);
            return Err(ChatError::RateLimited {
                retry_after_secs: retry_after,
            });
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|_| ChatError::Transport("reading the response failed".into()))?
            .to_vec();
        Ok((status, bytes))
    }

    async fn json(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ChatError> {
        let (status, bytes) = self.request(method, path, body).await?;
        if !(200..300).contains(&status) {
            // Fixed-string errors only: the body may echo identifiers, never
            // copy it into an error.
            return Err(ChatError::Api(format!("HTTP {status}")));
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| ChatError::Decode("response is not valid JSON".into()))
    }

    /// `GET /gateway/bot` — the websocket URL for this bot.
    pub(crate) async fn gateway_url(&self) -> Result<String, ChatError> {
        let v = self
            .json(reqwest::Method::GET, "/gateway/bot", None)
            .await?;
        v.get("url")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| ChatError::Decode("gateway/bot result has no url".into()))
    }

    /// `POST /channels/{id}/messages` — send one message; returns the
    /// message id.
    pub(crate) async fn send_message(
        &self,
        channel_id: i64,
        content: &str,
    ) -> Result<i64, ChatError> {
        self.post_message_body(channel_id, &serde_json::json!({"content": content}))
            .await
    }

    /// `POST /channels/{id}/messages` with any body (an approval prompt
    /// carries components too); returns the message id.
    pub(crate) async fn post_message_body(
        &self,
        channel_id: i64,
        body: &Value,
    ) -> Result<i64, ChatError> {
        let v = self
            .json(
                reqwest::Method::POST,
                &format!("/channels/{channel_id}/messages"),
                Some(body),
            )
            .await?;
        v.get("id")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<u64>().ok())
            .map(|id| id as i64)
            .ok_or_else(|| ChatError::Decode("message result has no id".into()))
    }

    /// `PATCH /channels/{id}/messages/{mid}` — edit a message; `body` is the
    /// full patch (content and components).
    pub(crate) async fn edit_message(
        &self,
        channel_id: i64,
        message_id: i64,
        body: &Value,
    ) -> Result<(), ChatError> {
        self.json(
            reqwest::Method::PATCH,
            &format!("/channels/{channel_id}/messages/{message_id}"),
            Some(body),
        )
        .await
        .map(|_| ())
    }

    /// `POST /interactions/{id}/{token}/callback` — acknowledge a button
    /// press with type 6 (`DEFERRED_UPDATE_MESSAGE`): the adapter edits the
    /// message right after, which is Discord's form of the callback answer.
    pub(crate) async fn interaction_callback(
        &self,
        id: &str,
        token: &str,
    ) -> Result<(), ChatError> {
        self.request(
            reqwest::Method::POST,
            &format!("/interactions/{id}/{token}/callback"),
            Some(&serde_json::json!({"type": 6})),
        )
        .await
        .map(|_| ())
    }

    /// `POST /channels/{id}/typing` — show the typing indicator.
    pub(crate) async fn typing(&self, channel_id: i64) -> Result<(), ChatError> {
        self.request(
            reqwest::Method::POST,
            &format!("/channels/{channel_id}/typing"),
            None,
        )
        .await
        .map(|_| ())
    }
}

/// Parse a snowflake string field from a channel object (slice 2 uses this
/// for interaction payloads).
#[allow(dead_code)]
fn channel_id_of(v: &Value) -> Option<i64> {
    v.get("id")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .map(|id| id as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_detection() {
        assert!(is_loopback("http://127.0.0.1:1234"));
        assert!(is_loopback("http://localhost:80"));
        assert!(is_loopback("http://[::1]:8080"));
        assert!(!is_loopback("https://discord.com/api/v10"));
        assert!(!is_loopback("not a url"));
    }
}
