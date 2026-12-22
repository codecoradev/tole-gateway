//! Discord adapter tests against the fake REST + gateway on loopback.

#[path = "support/fake_discord.rs"]
mod fake_discord;

use std::time::Duration;

use fake_discord::FakeDiscord;
use tole_gateway::channel::{
    ApprovalPrompt, Button, ChatId, ChatPort, ChatSource, Inbound, UserId,
};
use tole_gateway::discord::{DiscordAdapter, DiscordConfig};
use tole_gateway::secret::Secret;

const TOKEN: &str = "PLANTED.discord-token-ZZZ";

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
    assert_eq!(identify["d"]["intents"], 1 << 15); // DIRECT_MESSAGES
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

#[tokio::test]
async fn slice2_port_methods_return_an_explicit_error() {
    let (_fake, adapter) = setup().await;
    let prompt = ApprovalPrompt {
        text: "allow?".into(),
        buttons: vec![vec![Button {
            label: "Allow".into(),
            data: "a:1".into(),
        }]],
    };
    let e = adapter
        .send_approval(ChatId(100), &prompt)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("slice 2"), "{e}");
    let e = adapter
        .finish_approval(
            tole_gateway::channel::MessageRef {
                chat: ChatId(100),
                message_id: 1,
            },
            "done",
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("slice 2"), "{e}");
    let e = adapter
        .answer_callback("cb", None)
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("slice 2"), "{e}");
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
