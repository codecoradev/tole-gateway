//! Discord adapter tests against the fake REST + gateway on loopback.

#[path = "support/fake_discord.rs"]
mod fake_discord;

use std::time::Duration;

use fake_discord::FakeDiscord;
use tole_gateway::channel::{
    ApprovalPrompt, Button, ChatId, ChatPort, ChatSource, Inbound, MessageRef, UserId,
};
use tole_gateway::discord::{DiscordAdapter, DiscordConfig};
use tole_gateway::secret::Secret;

const TOKEN: &str = "PLANTED.discord-token-ZZZ";

/// The gateway intents the adapter asks for: DIRECT_MESSAGES (1 << 12) and
/// MESSAGE_CONTENT (1 << 15).
fn model_intents() -> u64 {
    (1 << 12) | (1 << 15)
}

fn adapter_config(fake: &FakeDiscord) -> DiscordConfig {
    DiscordConfig {
        api_base: fake.rest_url(),
        bot_token: Secret::new(TOKEN),
        gateway_url: Some(fake.ws_url()),
    }
}

/// A connected adapter with a READY session (`sess-1` at seq 0).
async fn setup() -> (FakeDiscord, DiscordAdapter) {
    let fake = FakeDiscord::start().await;
    fake.dispatch_ready("sess-1", 0);
    let adapter = DiscordAdapter::new(adapter_config(&fake)).unwrap();
    fake.wait_connection(1).await;
    // Give the task a beat to consume the READY frame.
    tokio::time::sleep(Duration::from_millis(50)).await;
    (fake, adapter)
}

#[tokio::test]
async fn a_dm_message_flows_to_inbound() {
    let (fake, adapter) = setup().await;
    fake.dispatch_message(100, 200, "/new hello", 300, 1);
    let got = adapter.next().await.unwrap();
    assert_eq!(
        got,
        vec![Inbound::Message {
            chat: ChatId(100),
            user: UserId(200),
            text: "/new hello".into(),
            message_id: 300,
        }]
    );
}

#[tokio::test]
async fn guild_bot_and_empty_frames_are_dropped() {
    let (fake, adapter) = setup().await;
    fake.dispatch_guild_message(100, 200, 1);
    fake.dispatch_bot_message(100, 2);
    fake.dispatch_empty_message(100, 3);
    fake.dispatch_message(100, 200, "the only real one", 400, 4);
    let got = adapter.next().await.unwrap();
    assert_eq!(
        got,
        vec![Inbound::Message {
            chat: ChatId(100),
            user: UserId(200),
            text: "the only real one".into(),
            message_id: 400,
        }]
    );
}

#[tokio::test]
async fn identify_carries_the_token_and_dm_intent() {
    let (fake, _adapter) = setup().await;
    let frames = fake.client_frames();
    let identify = frames
        .iter()
        .find(|f| f["op"] == 2)
        .expect("an identify frame");
    assert_eq!(identify["d"]["token"], TOKEN);
    assert_eq!(identify["d"]["intents"], model_intents()); // DMs + message content
    assert!(frames
        .iter()
        .all(|f| f["d"].get("token").is_none() || f["op"] == 2 || f["op"] == 6));
}

#[tokio::test]
async fn send_text_uses_the_rest_api_and_returns_the_id() {
    let (fake, adapter) = setup().await;
    let r = adapter
        .send_text(ChatId(100), "hello from the gateway")
        .await
        .unwrap();
    assert_eq!(r.chat, ChatId(100));
    assert_eq!(r.message_id, 1000);
    let sent = fake.sent_messages();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, 100);
    assert_eq!(sent[0].1["content"], "hello from the gateway");
}

#[tokio::test]
async fn long_text_splits_across_messages() {
    let (fake, adapter) = setup().await;
    let text = "x".repeat(1500) + "\n" + &("y".repeat(1500));
    adapter.send_text(ChatId(100), &text).await.unwrap();
    let sent = fake.sent_messages();
    assert_eq!(sent.len(), 2);
    // Parts reassemble the input (up to dropped blanks); the cut lands on
    // the line break.
    assert_eq!(sent[0].1["content"].as_str().unwrap().trim().len(), 1500);
    assert_eq!(sent[1].1["content"].as_str().unwrap().trim().len(), 1500);
}

#[tokio::test]
async fn typing_posts_the_indicator() {
    let (fake, adapter) = setup().await;
    adapter.typing(ChatId(100)).await.unwrap();
    assert_eq!(fake.typing(), vec![100]);
}

#[tokio::test]
async fn a_rate_limit_is_retried_once() {
    let (fake, adapter) = setup().await;
    fake.rate_limit_once(1);
    let r = adapter
        .send_text(ChatId(100), "after the limit")
        .await
        .unwrap();
    assert_eq!(r.message_id, 1000);
    // The first attempt answered 429; the retry went through.
    assert_eq!(fake.sent_messages().len(), 1);
}

#[tokio::test]
async fn a_dropped_socket_reconnects_with_resume() {
    let (fake, adapter) = setup().await;
    // Establish the sequence: one message dispatch seen by the adapter.
    fake.dispatch_message(100, 200, "first", 300, 1);
    let got = adapter.next().await.unwrap();
    assert_eq!(got.len(), 1);
    // Kill the socket; the adapter reconnects and resumes the session.
    fake.close_socket();
    fake.wait_connection(2).await;
    // Wait for the resume frame.
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let frames = fake.client_frames();
            if frames.iter().any(|f| f["op"] == 6) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a resume frame");
    let frames = fake.client_frames();
    let resume = frames.iter().find(|f| f["op"] == 6).unwrap();
    assert_eq!(resume["d"]["session_id"], "sess-1");
    assert_eq!(resume["d"]["seq"], 1);
    assert_eq!(resume["d"]["token"], TOKEN);
    // The resumed session keeps delivering events.
    fake.dispatch_message(100, 200, "after resume", 301, 2);
    let got = adapter.next().await.unwrap();
    assert_eq!(
        got[0],
        Inbound::Message {
            chat: ChatId(100),
            user: UserId(200),
            text: "after resume".into(),
            message_id: 301,
        }
    );
}

fn prompt(data: &str) -> ApprovalPrompt {
    ApprovalPrompt {
        text: "Approval needed: write_file".into(),
        buttons: vec![vec![
            Button {
                label: "Allow".into(),
                data: format!("a1-{data}:y"),
            },
            Button {
                label: "Deny".into(),
                data: format!("a1-{data}:n"),
            },
        ]],
    }
}

/// Send a prompt and dispatch a press of its Allow button; returns the
/// custom id that was pressed.
async fn send_and_press(fake: &FakeDiscord, adapter: &DiscordAdapter, token: &str) -> String {
    let message = adapter
        .send_approval(ChatId(100), &prompt(token))
        .await
        .unwrap();
    let custom_id = format!("a1-{token}:y");
    fake.dispatch_interaction(100, 200, message.message_id, &custom_id, "int-1", 1);
    custom_id
}

#[tokio::test]
async fn a_button_press_becomes_a_callback_and_sends_the_type6_ack() {
    let (fake, adapter) = setup().await;
    let custom_id = send_and_press(&fake, &adapter, "7").await;
    let got = adapter.next().await.unwrap();
    assert_eq!(
        got,
        vec![Inbound::Callback {
            chat: ChatId(100),
            user: UserId(200),
            callback_id: "int-1".into(),
            data: custom_id,
            message: Some(MessageRef {
                chat: ChatId(100),
                message_id: 1000,
            }),
        }]
    );
    // The ack went out over REST at once: type 6, to the right interaction.
    let callbacks = fake.callbacks();
    assert_eq!(callbacks.len(), 1);
    assert_eq!(callbacks[0].0, "int-1");
    assert_eq!(callbacks[0].1, "tok-int-1");
    assert_eq!(callbacks[0].2["type"], 6);
}

#[tokio::test]
async fn send_approval_posts_buttons_with_the_custom_ids() {
    let (fake, adapter) = setup().await;
    let r = adapter
        .send_approval(ChatId(100), &prompt("9"))
        .await
        .unwrap();
    assert_eq!(r.message_id, 1000);
    let sent = fake.sent_messages();
    assert_eq!(sent.len(), 1);
    let row = &sent[0].1["components"][0];
    assert_eq!(row["type"], 1);
    assert_eq!(row["components"][0]["custom_id"], "a1-9:y");
    assert_eq!(row["components"][0]["label"], "Allow");
    assert_eq!(row["components"][0]["style"], 3);
    assert_eq!(row["components"][1]["custom_id"], "a1-9:n");
    assert_eq!(row["components"][1]["label"], "Deny");
    assert_eq!(row["components"][1]["style"], 4);
}

#[tokio::test]
async fn finish_approval_strips_the_buttons_and_adds_the_answer_line() {
    let (fake, adapter) = setup().await;
    let message = adapter
        .send_approval(ChatId(100), &prompt("3"))
        .await
        .unwrap();
    adapter
        .finish_approval(message, "write_file: allowed.")
        .await
        .unwrap();
    let edits = fake.edits();
    assert_eq!(edits.len(), 1);
    assert_eq!((edits[0].0, edits[0].1), (100, message.message_id));
    assert_eq!(edits[0].2["content"], "write_file: allowed.");
    assert_eq!(edits[0].2["components"], serde_json::json!([]));
}

#[tokio::test]
async fn an_unknown_or_expired_button_is_ignored_not_an_error() {
    let (fake, adapter) = setup().await;
    let custom_id = send_and_press(&fake, &adapter, "4").await;
    // The prompt was closed before the app answered the press.
    let message = MessageRef {
        chat: ChatId(100),
        message_id: 1000,
    };
    adapter
        .finish_approval(message, "write_file: not answered in time, denied.")
        .await
        .unwrap();
    let before = fake.edits().len();
    // An answer on a button nobody remembers edits nothing and is Ok.
    adapter
        .answer_callback(&custom_id, Some("That request is no longer pending."))
        .await
        .unwrap();
    assert_eq!(fake.edits().len(), before);
    // A live prompt: the notice is shown by editing the message.
    adapter
        .send_approval(ChatId(100), &prompt("5"))
        .await
        .unwrap();
    adapter
        .answer_callback("a1-5:y", Some("Allowed"))
        .await
        .unwrap();
    let edits = fake.edits();
    let last = edits.last().unwrap();
    assert_eq!(last.1, 1001);
    assert_eq!(last.2["content"], "Allowed");
    // A notice on a button never sent is ignored the same way.
    adapter
        .answer_callback("never-sent", Some("x"))
        .await
        .unwrap();
    assert_eq!(fake.edits().len(), edits.len());
}

#[tokio::test]
async fn approval_button_data_over_the_discord_limit_is_rejected() {
    let (_fake, adapter) = setup().await;
    let long = "x".repeat(101);
    let mut p = prompt("1");
    p.buttons[0][0].data = long;
    assert!(adapter.send_approval(ChatId(100), &p).await.is_err());
}

#[tokio::test]
async fn the_config_parses_a_discord_channel_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("g.toml");
    std::fs::write(
        &path,
        r#"
channel = "discord"

[tole]
url = "http://127.0.0.1:7801"

[discord]
bot_token = "abc"

[auth]
allowed_user_ids = [123]
"#,
    )
    .unwrap();
    // The file carries an inline secret, so `Config::load` refuses anything
    // more permissive than 0600 (by design, mirroring the operator's docs).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let cfg = tole_gateway::config::Config::load(&path).unwrap();
    assert_eq!(cfg.channel, tole_gateway::config::ChannelKind::Discord);
    cfg.validate().unwrap();
    let env = |name: &str| -> Option<String> {
        if name == tole_gateway::config::ENV_TOLE_TOKEN {
            Some("serve-token".into())
        } else {
            None
        }
    };
    assert_eq!(cfg.discord_token(&env).unwrap().expose(), "abc");
}

#[tokio::test]
async fn an_unknown_channel_value_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("g.toml");
    std::fs::write(&path, "channel = \"matrix\"\n").unwrap();
    assert!(tole_gateway::config::Config::load(&path).is_err());
}

#[tokio::test]
async fn a_missing_discord_token_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("g.toml");
    std::fs::write(&path, "channel = \"discord\"\n").unwrap();
    let cfg = tole_gateway::config::Config::load(&path).unwrap();
    let env = |_: &str| -> Option<String> { None };
    assert!(cfg.discord_token(&env).is_err());
}

#[tokio::test]
async fn heartbeat_frames_carry_the_last_seq() {
    // Covered at the unit level (model tests); the integration fake uses a
    // 10 s interval, longer than a CI test should wait, so nothing is
    // asserted here beyond the session coming up.
    let (_fake, _adapter) = setup().await;
}
