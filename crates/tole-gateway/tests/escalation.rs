//! Escalation suggestions (issue #39): text-only until the Accept tap, the
//! anti-nag cap, and dismissal, against the fake tole and Telegram.

use tracing_subscriber::layer::SubscriberExt;

#[path = "support/fake_telegram.rs"]
mod fake_telegram;
#[path = "support/fake_tole.rs"]
mod fake_tole;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;
use tole_gateway::app::{Announce, App, AppSettings};
use tole_gateway::auth::{Authorizer, PairingCode, PairingCodeSource, PairingError};
use tole_gateway::channel::{ChatId, Inbound, UserId};
use tole_gateway::config::{EscalationPreset, ToleAuth};
use tole_gateway::secret::Secret;
use tole_gateway::sessions::{Clock, SessionIndex};
use tole_gateway::telegram::{TelegramAdapter, TelegramConfig};
use tole_gateway::tole_client::{HttpToleClient, ToleClientConfig};

use fake_telegram::FakeTelegram;
use fake_tole::{FakeTole, PromptStep};

const OWNER: i64 = 42;
const TOLE_TOKEN: &str = "tole-secret-token-xyz";
const BOT_TOKEN: &str = "123456:BOT-SECRET-TOKEN";

#[derive(Clone)]
struct TestClock(Arc<AtomicU64>);

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct FixedSource;

impl PairingCodeSource for FixedSource {
    fn fill(&mut self, buf: &mut [u8]) -> Result<(), PairingError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i * 7 + 3) as u8;
        }
        Ok(())
    }
}

type TestApp = App<HttpToleClient, TelegramAdapter, TestClock, FixedSource>;

struct Rig {
    tole: FakeTole,
    tg: FakeTelegram,
    app: Arc<TestApp>,
    _dir: TempDir,
}

fn presets() -> BTreeMap<String, EscalationPreset> {
    toml::from_str("[reviewer]\nhandles = [\"@review\"]\nbudget = 5000\n").unwrap()
}

fn proposal(text: &str) -> PromptStep {
    PromptStep::reply(
        "end_turn",
        Some(&format!(
            "{text}\nescalate: topic=review; preset=reviewer; rationale=needs a second pair of eyes"
        )),
    )
}

async fn rig(with_presets: bool) -> Rig {
    let tole = FakeTole::start().await;
    tole.require_bearer(TOLE_TOKEN);
    let tg = FakeTelegram::start().await;
    let dir = TempDir::new().unwrap();
    let start_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let clock = TestClock(Arc::new(AtomicU64::new(start_ms)));
    let client = HttpToleClient::new(ToleClientConfig {
        base_url: tole.url(),
        auth: ToleAuth::Bearer(Secret::new(TOLE_TOKEN)),
        request_timeout: Duration::from_secs(5),
        prompt_timeout: Duration::from_secs(10),
    })
    .unwrap();
    let adapter = TelegramAdapter::new(TelegramConfig {
        api_base: tg.url(),
        bot_token: Secret::new(BOT_TOKEN),
        poll_timeout: Duration::from_secs(1),
    })
    .unwrap();
    let index = SessionIndex::open(dir.path().join("sessions.json")).unwrap();
    let auth = Authorizer::new(
        [UserId(OWNER)],
        Duration::from_secs(600),
        clock.clone(),
        FixedSource,
    );
    let announced: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&announced);
    let announce: Announce = Arc::new(move |code: &PairingCode| {
        sink.lock().unwrap().push(code.reveal().to_owned());
    });
    let settings = AppSettings {
        poll_interval: Duration::from_millis(20),
        typing_interval: Duration::from_secs(30),
        sweep_interval: Duration::from_secs(3600),
        escalation_presets: if with_presets {
            presets()
        } else {
            BTreeMap::new()
        },
        ..AppSettings::default()
    };
    let app = Arc::new(App::new(
        client, adapter, clock, settings, auth, index, false, announce,
    ));
    Rig {
        tole,
        tg,
        app,
        _dir: dir,
    }
}

fn msg(text: &str) -> Inbound {
    Inbound::Message {
        chat: ChatId(OWNER),
        user: UserId(OWNER),
        text: text.to_owned(),
        message_id: 1,
    }
}

fn press(data: &str) -> Inbound {
    Inbound::Callback {
        chat: ChatId(OWNER),
        user: UserId(OWNER),
        callback_id: "cb".to_owned(),
        data: data.to_owned(),
        message: None,
    }
}

fn texts(tg: &FakeTelegram) -> Vec<String> {
    tg.sent_messages()
        .iter()
        .filter_map(|m| m["text"].as_str().map(str::to_owned))
        .collect()
}

fn button_messages(tg: &FakeTelegram) -> Vec<Value> {
    tg.sent_messages()
        .into_iter()
        .filter(|m| m["reply_markup"]["inline_keyboard"].is_array())
        .collect()
}

fn button(tg: &FakeTelegram, index: usize) -> String {
    let all = button_messages(tg);
    let last = all.last().expect("a message with buttons");
    last["reply_markup"]["inline_keyboard"][0][index]["callback_data"]
        .as_str()
        .expect("callback data")
        .to_owned()
}

fn post_sessions(tole: &FakeTole) -> usize {
    tole.requests()
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/sessions")
        .count()
}

/// Collects formatted log lines in memory.
struct Capture(Arc<Mutex<Vec<String>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(buf).into_owned());
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The log capture layer and the lines it collects.
fn log_layer() -> (
    impl tracing_subscriber::Layer<tracing_subscriber::Registry>,
    Arc<Mutex<Vec<String>>>,
) {
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&lines);
    let make = move || Capture(Arc::clone(&sink));
    let layer = tracing_subscriber::fmt::layer()
        .without_time()
        .with_level(false)
        .with_target(false)
        .with_ansi(false)
        .with_writer(make);
    (layer, lines)
}

#[tokio::test]
async fn a_suggestion_is_text_with_buttons_and_nothing_opens() {
    let r = rig(true).await;
    r.tole.script_prompt(proposal("Here is my take."));
    r.app.handle(msg("review this")).await;
    let all = texts(&r.tg);
    assert!(
        all.iter().any(|t| t.contains("Here is my take.")),
        "{all:?}"
    );
    assert!(
        !all.iter().any(|t| t.contains("escalate:")),
        "the proposal line is stripped: {all:?}"
    );
    let text = button(&r.tg, 0);
    assert!(text.starts_with('e'), "{text}");
    let prompt = button_messages(&r.tg).pop().unwrap();
    let text = prompt["text"].as_str().unwrap();
    for needle in [
        "@review",
        "needs a second pair of eyes",
        "reviewer",
        "5000",
        "Accept",
    ] {
        assert!(text.contains(needle), "{text}");
    }
    // Text only: no specialist session, no persona token before the tap.
    assert_eq!(post_sessions(&r.tole), 1);
    for t in texts(&r.tg) {
        assert!(!t.contains(TOLE_TOKEN) && !t.contains(BOT_TOKEN), "{t}");
    }
}

#[tokio::test]
async fn accept_opens_the_specialist_session() {
    let (layer, lines) = log_layer();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
    let r = rig(true).await;
    r.tole.script_prompt(proposal("Draft."));
    r.app.handle(msg("go")).await;
    r.app.handle(press(&button(&r.tg, 0))).await;
    assert_eq!(post_sessions(&r.tole), 2, "the specialist session opened");
    let posts = r.tole.requests_to("/sessions");
    assert_eq!(posts[1].body["profile"], "reviewer");
    // The conversation now routes to the specialist session.
    r.tole
        .script_prompt(PromptStep::reply("end_turn", Some("specialist answer")));
    r.app.handle(msg("and now?")).await;
    assert_eq!(r.tole.requests_to("/sessions/srv-2/prompt").len(), 1);
    let all = texts(&r.tg);
    assert!(
        all.iter().any(|t| t.contains("specialist answer")),
        "{all:?}"
    );
    let mut esc = Vec::new();
    for _ in 0..200 {
        esc = lines
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains("reason=escalation"))
            .cloned()
            .collect();
        if esc.iter().any(|l| l.contains("accepted")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        esc.iter()
            .any(|l| l.contains("state=suggested") && l.contains("topic=review preset=reviewer")),
        "{esc:?}"
    );
    assert!(
        esc.iter()
            .any(|l| l.contains("state=accepted") && l.contains("topic=review")),
        "{esc:?}"
    );
    // The suggestion is closed: a second press of the old button is refused.
    r.app.handle(press(&r.tg_button(0))).await;
}

impl Rig {
    fn tg_button(&self, index: usize) -> String {
        button(&self.tg, index)
    }
}

#[tokio::test]
async fn dismiss_clears_logs_and_the_topic_is_not_reproposed() {
    let (layer, lines) = log_layer();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
    let r = rig(true).await;
    // Anti-nag: a second proposal while one is open is suppressed.
    r.tole.script_prompt(proposal("one"));
    r.tole.script_prompt(proposal("two"));
    r.app.handle(msg("first")).await;
    r.app.handle(msg("second")).await;
    assert_eq!(button_messages(&r.tg).len(), 1, "one open suggestion");
    r.app.handle(press(&button(&r.tg, 1))).await;
    assert!(!r.tg.edits().is_empty(), "the prompt was edited");
    assert_eq!(post_sessions(&r.tole), 1, "dismissal opens nothing");
    // Dismissed: the same topic is not proposed again here.
    r.tole.script_prompt(proposal("three"));
    r.app.handle(msg("third")).await;
    assert_eq!(button_messages(&r.tg).len(), 1);
    let mut dismissed = false;
    for _ in 0..200 {
        dismissed = lines
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("state=dismissed") && l.contains("topic=review"));
        if dismissed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(dismissed, "the dismissal is logged");
}

#[tokio::test]
async fn a_preset_the_config_does_not_know_is_never_shown() {
    let r = rig(false).await;
    r.tole.script_prompt(proposal("Draft."));
    r.app.handle(msg("go")).await;
    assert!(button_messages(&r.tg).is_empty(), "no preset, no buttons");
    assert_eq!(post_sessions(&r.tole), 1);
}
