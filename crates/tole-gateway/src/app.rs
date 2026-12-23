//! The dispatcher: wires the chat channel, the tole serve client, the allowlist,
//! the session index and the approval buttons together.
//!
//! - An authorized text message becomes `POST /sessions/{id}/prompt`.
//! - `approval_required` becomes an approval prompt with Allow and Deny
//!   buttons; a press decides through `POST /approvals/{id}/decision`, the one
//!   gate. An unanswered approval is denied.
//! - After an allow the resumed turn has no HTTP answer, so the app polls
//!   `GET /approvals?session=` and `GET /sessions/{id}/status` until the
//!   session is idle and then reads the new log entries for the final answer.
//!   With the webhook receiver on ([`crate::notify`]) the wait is event-driven:
//!   an approval the resumed turn raises arrives as `approval_requested`, and
//!   the turn's end as `turn_finished`, after which the app reads the log once
//!   from its own cursor. Events are hints (volatile in tole, lost on a serve
//!   restart), so the status, log and approval polls stay as a slow fallback
//!   every `fallback_poll_secs`.
//! - One turn at a time per chat. A message that arrives while a turn runs or
//!   an approval is pending is answered with a short notice, never queued.
//! - Chats that are not authorized get no reply at all, except that an unknown
//!   user who sends the pairing code is paired.
//! - Replies are short, secret-free sentences; message text is never logged.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use crate::approvals::{ApprovalButtons, Resolve};
use crate::auth::{Authorizer, PairOutcome, PairingCode, PairingCodeSource};
use crate::channel::{ChatId, ChatPort, ChatSource, Inbound, MessageRef, UserId};
use crate::config::{Config, EscalationPreset};
use crate::error::{ChatError, ToleError};
use crate::escalation::{split_reply, Suggestion, SuggestionButtons, SuggestionPress};
use crate::laya::{prompt_prefix_sha256, GuardVerdict, LayaGuard};
use crate::mentions::{self, Mention, Resolved};
use crate::notify::{NotifyHub, TurnCode, TurnFinished, TurnStatus};
use crate::sessions::{can_force_new, plan, plan_persona, Clock, NewReason, Plan, SessionIndex};
use crate::tole_client::ToleApi;
use crate::types::{ApprovalRow, ApprovalStatus, Decision, PromptOutcome};
use serde_json::Value;

const HELP: &str = "\
I pass your messages to tole and bring the answers back.\n\
\n\
/new      start a fresh session\n\
/cancel   stop the running turn, or deny a pending approval\n\
/status   show the state of the current session\n\
/persona  list, select or clear the chat's persona (/persona help)\n\
/discuss  start a discussion between personas: /discuss a,b question\n\
/help     this message\n\
\n\
When tole needs permission for an action I show Allow and Deny buttons. \
An approval you do not answer is denied.";

const PERSONA_USAGE: &str = "\
Usage:\n\
/persona list            — personas the gateway knows\n\
/persona use <name>      — make <name> the default persona for this chat\n\
/persona reset           — back to the default routing\n\
/persona show <name>     — which profile a handle resolves to";

/// Timing knobs. The defaults suit production; tests shorten them.
#[derive(Debug, Clone)]
pub struct AppSettings {
    /// The tole profile every chat session opens under.
    pub profile: Option<String>,
    /// The fallback profile when `profile` is unset.
    pub default_profile: Option<String>,
    /// Working directory for new sessions.
    pub cwd: Option<String>,
    /// A new session starts after this long without an owner message.
    pub rollover: Duration,
    /// Poll interval while waiting for a resumed turn.
    pub poll_interval: Duration,
    /// Give up waiting for a resumed turn after this long.
    pub watch_timeout: Duration,
    /// After an allow, how long to wait for the resumed turn to show any sign
    /// of life before reporting that it finished without output.
    pub resume_grace: Duration,
    /// How often to refresh the typing indicator during a turn.
    pub typing_interval: Duration,
    /// How often to sweep unanswered approvals and refresh the pairing code.
    pub sweep_interval: Duration,
    /// How long a pairing code stays valid (must match the authorizer).
    pub pairing_ttl: Duration,
    /// The escalation presets a fallback-session suggestion may name (issue
    /// #39). Empty: no suggestion is ever shown.
    pub escalation_presets: BTreeMap<String, EscalationPreset>,
    /// Mentionable handles and the profile each routes to
    /// (`[gateway.mentions]`, issue #41). Empty: every `@handle` resolves by
    /// identity.
    pub mentions: BTreeMap<String, String>,
    /// Options of a multi-mention discussion run (issue #45). `None`: tole's
    /// own default (the gateway sends nothing).
    pub discussion_budget_tokens: Option<u64>,
    /// See [`AppSettings::discussion_budget_tokens`].
    pub discussion_max_rounds: Option<u32>,
    /// Acceptance criteria of a folded discussion run (1-12 items). `None`:
    /// the question itself becomes the single criterion.
    pub discussion_criteria: Option<Vec<String>>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            profile: None,
            default_profile: None,
            cwd: None,
            rollover: Duration::from_secs(4 * 3600),
            poll_interval: Duration::from_secs(1),
            watch_timeout: Duration::from_secs(30 * 60),
            resume_grace: Duration::from_secs(8),
            typing_interval: Duration::from_secs(4),
            sweep_interval: Duration::from_secs(30),
            pairing_ttl: Duration::from_secs(600),
            escalation_presets: BTreeMap::new(),
            mentions: BTreeMap::new(),
            discussion_budget_tokens: None,
            discussion_max_rounds: None,
            discussion_criteria: None,
        }
    }
}

impl AppSettings {
    /// Settings taken from a validated configuration.
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            profile: cfg.tole.profile.clone(),
            default_profile: cfg.tole.default_profile.clone(),
            cwd: cfg.tole.cwd.clone(),
            rollover: Duration::from_secs(cfg.sessions.rollover_hours.saturating_mul(3600)),
            pairing_ttl: Duration::from_secs(cfg.auth.pairing_ttl_secs),
            escalation_presets: cfg.escalation_presets.clone(),
            mentions: cfg.gateway.mentions.clone(),
            discussion_budget_tokens: cfg.gateway.discussion.budget_tokens,
            discussion_max_rounds: cfg.gateway.discussion.max_rounds,
            discussion_criteria: cfg.gateway.discussion.criteria.clone(),
            ..Self::default()
        }
    }

    /// The profile a chat session opens under, in precedence order: a chat
    /// binding (none exists yet), `profile`, `default_profile`, then tole's
    /// own default (`None`).
    pub fn resolve_profile(&self) -> Option<&str> {
        self.profile.as_deref().or(self.default_profile.as_deref())
    }
}

/// `state=` of the route line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteState {
    New,
    Resumed,
}

impl RouteState {
    fn as_str(self) -> &'static str {
        match self {
            RouteState::New => "new",
            RouteState::Resumed => "resumed",
        }
    }
}

/// `reason=` of the route line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteReason {
    First,
    Idle,
    Rollover,
    Fallback,
    /// An escalation suggestion was accepted and a specialist session
    /// opened (issue #39).
    Escalation,
    /// A leading `@handle` routed the message to a persona session (#41).
    Mention,
}

impl RouteReason {
    fn as_str(self) -> &'static str {
        match self {
            RouteReason::First => "first",
            RouteReason::Idle => "idle",
            RouteReason::Rollover => "rollover",
            RouteReason::Fallback => "fallback",
            RouteReason::Escalation => "escalation",
            RouteReason::Mention => "mention",
        }
    }
}

/// The transparency line of an escalation suggestion event (issue #39): the
/// suggestion, its acceptance and its dismissal. Pure; logged at INFO. No
/// message text: the topic key and the preset name only.
fn escalation_line(
    chat: ChatId,
    session: &str,
    event: &str,
    topic: &str,
    preset: Option<&str>,
) -> String {
    format!(
        "route: chat={} session={} state={} reason=escalation topic={} preset={}",
        chat.0,
        session,
        event,
        topic,
        preset.unwrap_or("none")
    )
}

/// The outcome a chat reader sees — not raw JSON (found live: an end user
/// should not have to read a gate-report object). A `report` field is the
/// run's own summary; otherwise one `key: value` line per field, nested
/// values compact.
fn render_outcome(outcome: &Value) -> String {
    match outcome {
        Value::Object(map) => {
            if let Some(Value::String(report)) = map.get("report") {
                return report.clone();
            }
            // Gate reports carry the prose in `text` (issue #53 live
            // feedback: `{"gate":"report","text":"..."}` reached the chat
            // as raw JSON). Same rule as sanitize_gate_report below.
            if map.get("gate").and_then(Value::as_str) == Some("report") {
                if let Some(Value::String(text)) = map.get("text") {
                    return sanitize_gate_report(text);
                }
            }
            map.iter()
                .map(|(k, v)| match v {
                    Value::String(s) => format!("• {k}: {s}"),
                    other => format!("• {k}: {other}"),
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Serve-side gate reports arrive as a JSON envelope (`{"gate":"report",
/// "text": ...}`); the chat user sees the text, not the envelope (issue #53
/// live feedback: the envelope reached the chat as raw JSON). Internal
/// discussion markers (`<<<BEGIN ... >>>`) stay out of the chat too.
/// Pure; applied at the one place log text is read.
fn sanitize_gate_report(text: &str) -> String {
    let mut out = match serde_json::from_str::<serde_json::Value>(text) {
        Ok(Value::Object(map))
            if map.get("gate").and_then(Value::as_str) == Some("report")
                && map.get("text").and_then(Value::as_str).is_some() =>
        {
            map["text"].as_str().unwrap_or(text).to_owned()
        }
        _ => text.to_owned(),
    };
    while let Some(start) = out.find("<<<BEGIN") {
        match out[start..].find(">>>") {
            Some(rel) => out.replace_range(start..start + rel + 3, ""),
            None => break,
        }
    }
    out.trim().to_owned()
}

/// The transparency line for one session-routing decision. Pure; the app
/// logs it at INFO. A mention appends ` mention=<handle>` (issue #41).
fn route_line(
    chat: ChatId,
    id: &str,
    state: RouteState,
    reason: RouteReason,
    fallback: bool,
    profile: Option<&str>,
    mention: Option<&str>,
) -> String {
    format!(
        "route: chat={} session={} state={} reason={} fallback={} profile={}{}",
        chat.0,
        id,
        state.as_str(),
        reason.as_str(),
        fallback,
        profile.unwrap_or("tole-default"),
        mention.map(|h| format!(" mention={h}")).unwrap_or_default()
    )
}

/// Where the one-time pairing code is shown to the operator (the console).
pub type Announce = Arc<dyn Fn(&PairingCode) + Send + Sync>;

struct Pending {
    approval_id: String,
    session_id: String,
    tool: String,
    message: MessageRef,
}

#[derive(Default)]
struct ChatRun {
    busy: bool,
    pending: Option<Pending>,
    /// The message carrying the chat's open suggestion buttons (issue #39).
    suggestion: Option<(Suggestion, MessageRef)>,
    /// The notice line owed to the chat when the running turn fell back from
    /// an unknown handle (issue #41); said once with the answer, then cleared.
    fallback_notice: Option<String>,
}

struct Inner<K: Clock, S: PairingCodeSource> {
    auth: Authorizer<K, S>,
    index: SessionIndex,
    buttons: ApprovalButtons,
    /// Suggestion buttons (issue #39); an `e`-prefixed token never resolves
    /// as an approval and vice versa.
    suggestion_buttons: SuggestionButtons,
    chats: HashMap<ChatId, ChatRun>,
    /// The persona `/persona use <name>` selected for a chat (issue #53):
    /// the chat's plain messages route to that persona's durable session
    /// until `/persona reset`. In-memory on purpose — a restart returns to
    /// the default routing.
    active_persona: HashMap<ChatId, String>,
    pairing_mode: bool,
    pairing_expires_ms: Option<u64>,
    /// Approvals whose denial could not be recorded; the next sweep retries.
    retry_deny: Vec<String>,
}

/// Most approvals kept for a retried denial.
const MAX_RETRY_DENY: usize = 16;
/// Most entry pages read at once when the resumed turn is idle.
const MAX_IDLE_PAGES: usize = 20;
/// Attempts at the baseline read before an allow.
const BASELINE_TRIES: usize = 3;

const DENY_NOT_RECORDED: &str =
    "I could not record the denial. tole will deny the request when it \
expires (15 minutes).";

/// What went wrong while serving a message.
enum Fail {
    Tole(ToleError),
    /// The session index could not be saved.
    State,
    /// Blocked by the optional Laya prompt pre-classification guard.
    GuardRejected {
        injection: f64,
    },
}

impl From<ToleError> for Fail {
    fn from(e: ToleError) -> Self {
        Fail::Tole(e)
    }
}

/// The gateway application, generic over the tole client and the chat port so
/// tests can drive it with fakes.
pub struct App<T, C, K: Clock, S: PairingCodeSource> {
    tole: T,
    chat: C,
    clock: K,
    settings: AppSettings,
    inner: Mutex<Inner<K, S>>,
    announce: Announce,
    /// Present when the webhook receiver is on.
    notify: Option<Arc<NotifyHub>>,
    /// Present when the optional Laya prompt guard is configured.
    laya: Option<LayaGuard>,
}

enum Command {
    New,
    Cancel,
    Status,
    Help,
    /// Persona surface (issue #53): list/use/reset/show.
    Persona,
    /// `/discuss a,b <question>` — one discussion run (issue #53).
    Discuss,
    Unknown,
}

fn parse_command(text: &str) -> Option<Command> {
    let t = text.trim_start();
    if !t.starts_with('/') {
        return None;
    }
    let word = t.split_whitespace().next().unwrap_or("").to_lowercase();
    Some(match word.as_str() {
        "/new" => Command::New,
        "/cancel" => Command::Cancel,
        "/status" => Command::Status,
        "/help" | "/start" => Command::Help,
        "/persona" => Command::Persona,
        "/discuss" => Command::Discuss,
        _ => Command::Unknown,
    })
}

fn cap(text: &str, max: usize) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max {
        one
    } else {
        let cut: String = one.chars().take(max).collect();
        format!("{cut}...")
    }
}

fn reply_text(stop_reason: &str, text: Option<&str>) -> String {
    match text {
        Some(t) if !t.trim().is_empty() => t.to_owned(),
        _ => match stop_reason {
            "cancelled" => "Cancelled.".to_owned(),
            "end_turn" => "Done (no text answer).".to_owned(),
            other => format!("The turn stopped ({}) without an answer.", cap(other, 40)),
        },
    }
}

/// The fixed line for a turn end that has no answer to show. The words come
/// from the gateway, never from the event (which carries no text).
fn turn_end_text(status: TurnStatus, code: Option<TurnCode>) -> Option<&'static str> {
    Some(match (status, code) {
        (TurnStatus::Cancelled, _) => "The turn was cancelled.",
        (TurnStatus::Detached, _) => "The turn was detached.",
        (TurnStatus::BudgetExhausted, _) => "The turn stopped: its budget ran out.",
        (TurnStatus::Failed, Some(TurnCode::Provider)) => {
            "The turn failed: the model provider returned an error."
        }
        (TurnStatus::Failed, Some(TurnCode::Storage)) => {
            "The turn failed: tole could not write the session log."
        }
        (TurnStatus::Failed, _) => "The turn failed inside tole.",
        (TurnStatus::Blocked, Some(TurnCode::Loop)) => {
            "The turn was stopped: it kept repeating the same tool call."
        }
        (TurnStatus::Blocked, Some(TurnCode::UnknownTool)) => {
            "The turn was stopped: the model asked for a tool that does not exist."
        }
        (TurnStatus::Blocked, Some(TurnCode::StopGate)) => "The turn was stopped by a stop gate.",
        (TurnStatus::Blocked, Some(TurnCode::Approval)) => {
            "The turn stopped: a call needed an approval that was not granted."
        }
        (TurnStatus::Blocked, _) => "The turn was stopped by tole.",
        (TurnStatus::Completed | TurnStatus::ApprovalPending | TurnStatus::Other, _) => {
            return None
        }
    })
}

/// Whether a recorded turn end belongs to the leg that started after the
/// allow whose log position was `baseline`. A later leg has a larger
/// `last_seq`. At the same position only one stale event is possible: the
/// leg that stopped on the approval just decided (`ignore`); anything else
/// there is a resumed leg that ended before appending (tole D10).
fn is_new_turn_end(t: &TurnFinished, baseline: u64, ignore: &[String]) -> bool {
    match t.last_seq.cmp(&baseline) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => {
            !(t.status == TurnStatus::ApprovalPending
                && t.approval_id.as_ref().is_none_or(|a| ignore.contains(a)))
        }
    }
}

/// The state of one wait for a resumed turn.
struct Watch {
    started: Instant,
    /// The log position read so far.
    cursor: Option<u64>,
    seen_busy: bool,
    last_text: Option<String>,
}

/// How handling a `turn_finished` hint went.
enum Hint {
    /// The chat got its answer or its next approval.
    Done,
    /// The hint could not be used; the polls decide.
    Fallback,
}

/// True when tole does not know the session. A prompt to a session the server
/// no longer holds (after a restart) is answered `500 {"error": "unknown
/// session: <id>"}` by tole 0.11, not 404, so that text counts too.
fn is_unknown_session(e: &ToleError) -> bool {
    match e {
        ToleError::NotFound(_) => true,
        ToleError::Server(text) => text.trim_start().starts_with("unknown session"),
        _ => false,
    }
}

/// Whether tole's answer to a decision says the decision took effect. An allow
/// must come back `approved`; a deny `denied` (or `expired`, which also counts
/// as denied).
fn decision_applied(decision: Decision, status: &str) -> bool {
    match decision {
        Decision::Allow => status == "approved",
        Decision::Deny => status == "denied" || status == "expired",
    }
}

fn tole_error_text(e: &ToleError) -> String {
    match e {
        ToleError::Unauthorized => {
            "The gateway is not authorized to use tole. Check the tole token in the gateway \
             config."
                .to_owned()
        }
        ToleError::Busy => {
            "tole is still working on the previous message. Send /cancel to stop it.".to_owned()
        }
        ToleError::Timeout => {
            "tole did not answer in time. The turn may still be running; check /status.".to_owned()
        }
        ToleError::Transport(_) => "Cannot reach tole. Is `tole serve` running?".to_owned(),
        ToleError::Unavailable(_) => {
            "tole is at capacity right now. Try again in a minute.".to_owned()
        }
        ToleError::NotFound(_) => "tole does not know that session any more. Send /new.".to_owned(),
        other => format!("tole reported a problem: {}", cap(&other.to_string(), 200)),
    }
}

impl<T, C, K, S> App<T, C, K, S>
where
    T: ToleApi + 'static,
    C: ChatPort + 'static,
    K: Clock + Clone + 'static,
    S: PairingCodeSource + 'static,
{
    /// Build the app. `pairing_mode` is true when the allowlist is empty: the
    /// app then announces a one-time pairing code through `announce`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tole: T,
        chat: C,
        clock: K,
        settings: AppSettings,
        auth: Authorizer<K, S>,
        index: SessionIndex,
        pairing_mode: bool,
        announce: Announce,
    ) -> Self {
        Self {
            tole,
            chat,
            clock,
            settings,
            inner: Mutex::new(Inner {
                auth,
                index,
                buttons: ApprovalButtons::new(),
                suggestion_buttons: SuggestionButtons::new(),
                chats: HashMap::new(),
                active_persona: HashMap::new(),
                pairing_mode,
                pairing_expires_ms: None,
                retry_deny: Vec::new(),
            }),
            announce,
            notify: None,
            laya: None,
        }
    }

    /// Use the events a webhook receiver records instead of polling for the
    /// approvals a resumed turn raises. Polling stays as the fallback.
    #[must_use]
    pub fn with_notifications(mut self, hub: Arc<NotifyHub>) -> Self {
        self.notify = Some(hub);
        self
    }

    /// Attach the optional Laya prompt pre-classification guard.
    #[must_use]
    pub fn with_laya_guard(mut self, guard: LayaGuard) -> Self {
        self.laya = Some(guard);
        self
    }

    fn with<R>(&self, f: impl FnOnce(&mut Inner<K, S>) -> R) -> R {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        f(&mut guard)
    }

    async fn say(&self, chat: ChatId, text: &str) {
        if let Err(e) = self.chat.send_text(chat, text).await {
            warn!("could not send a message: {e}");
        }
    }

    async fn report(&self, chat: ChatId, fail: &Fail) {
        match fail {
            Fail::Tole(e) => {
                warn!("tole call failed: {e}");
                self.say(chat, &tole_error_text(e)).await;
            }
            Fail::State => {
                self.say(
                    chat,
                    "I could not save my session state, so I stopped. Check the gateway's state \
                     directory.",
                )
                .await;
            }
            Fail::GuardRejected { injection } => {
                let msg = format!(
                    "This message was blocked by the prompt guard (confidence {injection:.2}). \
                     If you believe this is a mistake, rephrase and try again."
                );
                self.say(chat, &msg).await;
            }
        }
    }

    /// Run until `shutdown` completes: poll the chat source, handle every event
    /// on its own task, and sweep unanswered approvals in the background.
    pub async fn run<Src: ChatSource>(
        self: Arc<Self>,
        source: &Src,
        shutdown: impl Future<Output = ()>,
    ) {
        self.ensure_pairing();
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let sweeper = {
            let app = Arc::clone(&self);
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(app.settings.sweep_interval);
                loop {
                    tokio::select! {
                        _ = tick.tick() => app.sweep().await,
                        _ = stop_rx.changed() => break,
                    }
                }
            })
        };
        tokio::pin!(shutdown);
        let mut backoff = Duration::from_secs(1);
        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    info!("shutting down");
                    break;
                }
                batch = source.next() => match batch {
                    Ok(events) => {
                        backoff = Duration::from_secs(1);
                        for event in events {
                            let app = Arc::clone(&self);
                            tokio::spawn(async move { app.handle(event).await });
                        }
                    }
                    Err(e) => {
                        warn!("polling the chat platform failed: {e}");
                        let wait = match e {
                            ChatError::RateLimited { retry_after_secs } => {
                                Duration::from_secs(retry_after_secs.clamp(1, 120))
                            }
                            _ => backoff,
                        };
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                        tokio::select! {
                            _ = &mut shutdown => break,
                            _ = tokio::time::sleep(wait) => {}
                        }
                    }
                }
            }
        }
        let _ = stop_tx.send(true);
        let _ = sweeper.await;
    }

    /// Handle one chat event.
    pub async fn handle(&self, event: Inbound) {
        match event {
            Inbound::Message {
                chat, user, text, ..
            } => self.on_message(chat, user, &text).await,
            Inbound::Callback {
                chat,
                user,
                callback_id,
                data,
                ..
            } => self.on_callback(chat, user, &callback_id, &data).await,
        }
    }

    /// Announce a pairing code when pairing is on and no valid code exists.
    pub fn ensure_pairing(&self) {
        let now = self.clock.now_ms();
        let ttl_ms = self.settings.pairing_ttl.as_millis() as u64;
        let code = self.with(|i| {
            if !i.pairing_mode || i.pairing_expires_ms.is_some_and(|e| now < e) {
                return None;
            }
            match i.auth.start_pairing() {
                Ok(code) => {
                    i.pairing_expires_ms = Some(now.saturating_add(ttl_ms));
                    Some(code)
                }
                Err(e) => {
                    warn!("cannot start pairing: {e}");
                    None
                }
            }
        });
        if let Some(code) = code {
            (self.announce)(&code);
        }
    }

    /// Deny through the gate. True when the denial is in place (recorded, or
    /// the approval is already gone); otherwise the id is kept for a retry.
    async fn deny_by_id(&self, id: &str) -> bool {
        match self.tole.decide(id, Decision::Deny).await {
            Ok(_) | Err(ToleError::NotFound(_)) => true,
            Err(e) => {
                warn!("could not deny an approval: {e}");
                self.with(|i| {
                    if !i.retry_deny.iter().any(|x| x == id) {
                        if i.retry_deny.len() >= MAX_RETRY_DENY {
                            i.retry_deny.remove(0);
                        }
                        i.retry_deny.push(id.to_owned());
                    }
                });
                false
            }
        }
    }

    /// Deny approvals nobody answered in time and refresh the pairing code.
    pub async fn sweep(&self) {
        let now = self.clock.now_ms();
        let retry = self.with(|i| std::mem::take(&mut i.retry_deny));
        for id in retry {
            self.deny_by_id(&id).await;
        }
        let expired = self.with(|i| i.buttons.expired_ids(now));
        for id in expired {
            let denied = self.deny_by_id(&id).await;
            let found = self.with(|i| {
                i.chats.iter_mut().find_map(|(chat, run)| {
                    run.pending
                        .take_if(|p| p.approval_id == id)
                        .map(|p| (*chat, p))
                })
            });
            if let Some((chat, p)) = found {
                let note = if denied {
                    format!("{}: not answered in time, denied.", cap(&p.tool, 60))
                } else {
                    format!("{}: not answered in time.", cap(&p.tool, 60))
                };
                if let Err(e) = self.chat.finish_approval(p.message, &note).await {
                    debug!("could not update an expired approval message: {e}");
                }
                if denied {
                    self.say(
                        chat,
                        "An approval was not answered in time and was denied. Send your message \
                         again if you still want it.",
                    )
                    .await;
                } else {
                    self.say(chat, DENY_NOT_RECORDED).await;
                }
            }
        }
        self.ensure_pairing();
    }

    async fn on_message(&self, chat: ChatId, user: UserId, text: &str) {
        if !self.with(|i| i.auth.is_authorized(user)) {
            self.try_pair(chat, user, text).await;
            return;
        }
        match parse_command(text) {
            Some(Command::New) => self.cmd_new(chat).await,
            Some(Command::Cancel) => self.cmd_cancel(chat).await,
            Some(Command::Status) => self.cmd_status(chat).await,
            Some(Command::Help) => self.say(chat, HELP).await,
            Some(Command::Persona) => self.cmd_persona(chat, text).await,
            Some(Command::Discuss) => self.cmd_discuss(chat, text).await,
            Some(Command::Unknown) => self.say(chat, "Unknown command. /help lists them.").await,
            None => self.on_text(chat, text).await,
        }
    }

    async fn try_pair(&self, chat: ChatId, user: UserId, text: &str) {
        let outcome = self.with(|i| {
            let o = i.auth.try_pair(user, text);
            if matches!(o, PairOutcome::Paired) {
                i.pairing_mode = false;
            }
            o
        });
        if matches!(outcome, PairOutcome::Paired) {
            info!("a user paired");
            let msg = format!(
                "Paired for this run. To keep access after a restart, add {} to allowed_user_ids \
                 in the gateway config.",
                user.0
            );
            self.say(chat, &msg).await;
        } else {
            debug!("dropped a message from an unauthorized user");
        }
    }

    async fn on_text(&self, chat: ChatId, text: &str) {
        enum Gate {
            Go,
            Busy,
            Pending(String),
        }
        let gate = self.with(|i| {
            let run = i.chats.entry(chat).or_default();
            if let Some(p) = &run.pending {
                Gate::Pending(p.tool.clone())
            } else if run.busy {
                Gate::Busy
            } else {
                run.busy = true;
                Gate::Go
            }
        });
        match gate {
            Gate::Busy => {
                self.say(
                    chat,
                    "Still working on the previous message. Send /cancel to stop it.",
                )
                .await
            }
            Gate::Pending(tool) => {
                let msg = format!(
                    "Waiting for your decision on {}. Press Allow or Deny, or send /cancel.",
                    cap(&tool, 60)
                );
                self.say(chat, &msg).await;
            }
            Gate::Go => {
                self.run_message(chat, text).await;
                self.with(|i| i.chats.entry(chat).or_default().busy = false);
            }
        }
    }

    /// The `/persona` surface (issue #53): list, use, reset, show. The
    /// config files stay the only way to create or change a persona — the
    /// chat commands read and select.
    async fn cmd_persona(&self, chat: ChatId, text: &str) {
        let args = text.trim().strip_prefix("/persona").unwrap_or("").trim();
        let mut sub = args.split_whitespace();
        match sub.next() {
            None | Some("list") => self.persona_list(chat).await,
            Some("use") => match sub.next() {
                Some(name) => self.persona_use(chat, name).await,
                None => self.say(chat, PERSONA_USAGE).await,
            },
            Some("reset") => self.persona_reset(chat).await,
            Some("show") => match sub.next() {
                Some(name) => self.persona_show(chat, name).await,
                None => self.say(chat, PERSONA_USAGE).await,
            },
            _ => self.say(chat, PERSONA_USAGE).await,
        }
    }

    async fn persona_list(&self, chat: ChatId) {
        let active = self.with(|i| i.active_persona.get(&chat).cloned());
        let used = self.with(|i| i.index.persona_rows(chat));
        // The serve's user-config profiles (tole #1238): the full menu,
        // including profiles this chat has never talked to. `None` on an
        // older serve or a failed call — degrade to the local knowledge.
        let profiles = self.tole.list_profiles().await;
        let mut lines: Vec<String> = Vec::new();
        let mut listed = std::collections::BTreeSet::new();
        for row in profiles.iter().flatten() {
            let Some(name) = row.get("name").and_then(|n| n.as_str()) else {
                continue;
            };
            let persona = row
                .get("persona")
                .and_then(|p| p.as_str())
                .unwrap_or_default();
            let what = if persona.is_empty() {
                format!("→ {name}")
            } else {
                format!("→ {name} — {persona}")
            };
            let mark = if active.as_deref() == Some(name) {
                " (active)"
            } else {
                ""
            };
            lines.push(format!("• @{name} {what}{mark}"));
            listed.insert(name.to_string());
        }
        for (h, p) in &self.settings.mentions {
            if listed.insert(h.clone()) {
                let mark = if active.as_deref() == Some(h.as_str()) {
                    " (active)"
                } else {
                    ""
                };
                lines.push(format!("• @{h} → {p}{mark}"));
            }
        }
        // What this chat actually talked to (issue #53 live feedback:
        // identity handles like @default were invisible to the list).
        for (h, p, sid) in used {
            if listed.insert(h.clone()) {
                let mark = if active.as_deref() == Some(h.as_str()) {
                    " (active)"
                } else {
                    ""
                };
                lines.push(format!("• @{h} → {p} (session {sid}){mark}"));
            }
        }
        if lines.is_empty() {
            lines.push(
                "No persona defined yet. A handle that names a profile still works as a mention \
                 or with /persona use."
                    .to_owned(),
            );
        }
        lines.push(
            "/persona use <name> selects; /persona reset returns to the default routing.".into(),
        );
        self.say(chat, &lines.join("\n")).await;
    }

    async fn persona_use(&self, chat: ChatId, name: &str) {
        let name = name.trim().trim_start_matches('@').to_lowercase();
        if !crate::config::valid_profile_name(&name) {
            let notice = mentions::fallback_notice(name.as_str(), self.settings.resolve_profile());
            self.say(chat, &notice).await;
            return;
        }
        match mentions::resolve(
            &name,
            &self.settings.mentions,
            self.settings.resolve_profile(),
        ) {
            Resolved::Explicit { .. } | Resolved::Identity { .. } => {
                self.with(|i| i.active_persona.insert(chat, name.clone()));
                self.say(
                    chat,
                    &format!(
                        "Persona @{name} is the default for this chat. Plain messages go to its \
                         session; /persona reset returns to the default routing."
                    ),
                )
                .await;
            }
            _ => {
                let notice = mentions::fallback_notice(&name, self.settings.resolve_profile());
                self.say(chat, &notice).await;
            }
        }
    }

    async fn persona_reset(&self, chat: ChatId) {
        let had = self.with(|i| i.active_persona.remove(&chat)).is_some();
        if had {
            self.say(chat, "Persona cleared; the default routing is back.")
                .await;
        } else {
            self.say(chat, "No persona is set for this chat.").await;
        }
    }

    async fn persona_show(&self, chat: ChatId, name: &str) {
        let name = name.trim().trim_start_matches('@').to_lowercase();
        match mentions::resolve(
            &name,
            &self.settings.mentions,
            self.settings.resolve_profile(),
        ) {
            Resolved::Explicit { profile } => {
                self.say(
                    chat,
                    &format!("@{name} → profile {profile} (explicit mapping)"),
                )
                .await;
            }
            Resolved::Identity { profile } => {
                self.say(chat, &format!("@{name} → profile {profile} (by identity)"))
                    .await;
            }
            _ => {
                self.say(
                    chat,
                    &mentions::fallback_notice(&name, self.settings.resolve_profile()),
                )
                .await
            }
        }
    }

    /// `/discuss a,b <question>` (issue #53): starts ONE discussion run with
    /// the named personas — the same path the `@a @b` fold uses. On
    /// Telegram this is the safe way to fold (an `@` token can link a real
    /// username there).
    async fn cmd_discuss(&self, chat: ChatId, text: &str) {
        let args = text.trim().strip_prefix("/discuss").unwrap_or("").trim();
        let (csv, question) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
        let handles: Vec<mentions::Mention> = csv
            .split(',')
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(|h| h.trim_start_matches('@').to_lowercase())
            .filter(|h| crate::config::valid_profile_name(h))
            .map(|h| mentions::Mention {
                handle: h,
                rest: String::new(),
            })
            .collect();
        if handles.len() < 2 {
            // Make the error teach the command: name the handles this chat
            // knows (issue #53 live feedback — the owner's first try sent a
            // question with no personas at all).
            let mut known: Vec<String> = self
                .tole
                .list_profiles()
                .await
                .unwrap_or_default()
                .iter()
                .filter_map(|r| r.get("name").and_then(|n| n.as_str()).map(str::to_string))
                .collect();
            for (h, _, _) in self.with(|i| i.index.persona_rows(chat)) {
                if !known.contains(&h) {
                    known.push(h);
                }
            }
            for h in self.settings.mentions.keys() {
                if !known.contains(h) {
                    known.push(h.clone());
                }
            }
            known.sort();
            let known_line = if known.is_empty() {
                String::new()
            } else {
                let names = known
                    .iter()
                    .map(|h| format!("@{h}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(" Known here: {names}.")
            };
            self.say(
                chat,
                &format!(
                    "Usage: /discuss <persona1>,<persona2>[,...] <question> — at least two \
                     personas, e.g. /discuss default,reviewer which db?{known_line}"
                ),
            )
            .await;
            return;
        }
        self.run_discussion(chat, question, &handles).await;
    }

    async fn run_message(&self, chat: ChatId, text: &str) {
        let handles = mentions::parse_all(text);
        // Two or more personas fold into ONE discussion run (issue #45, the
        // tole #977 amendment); a single mention keeps its persona session.
        if handles.len() > 1 {
            return self.run_discussion(chat, text, &handles).await;
        }
        let mention = mentions::parse(text);
        let active = self
            .with(|i| i.active_persona.get(&chat).cloned())
            .filter(|_| mention.is_none());
        let (session_id, profile, persona) = match &mention {
            Some(m) => match self.ensure_persona(chat, &m.handle).await {
                Ok(r) => r,
                Err(f) => return self.report(chat, &f).await,
            },
            None => match active {
                // `/persona use <name>` makes the chat's plain messages
                // route to that persona's durable session (issue #53).
                Some(handle) => match self.ensure_persona(chat, &handle).await {
                    Ok(r) => r,
                    Err(f) => return self.report(chat, &f).await,
                },
                None => match self.ensure_session(chat).await {
                    Ok(id) => (id, self.settings.resolve_profile().map(str::to_owned), None),
                    Err(f) => return self.report(chat, &f).await,
                },
            },
        };
        let body = mention.as_ref().map_or(text, |m| m.rest.as_str());
        let prompt = self.prompt_with_recovery(
            chat,
            &session_id,
            body,
            profile.as_deref(),
            persona.as_deref(),
        );
        tokio::pin!(prompt);
        let mut tick = tokio::time::interval(self.settings.typing_interval);
        let result = loop {
            tokio::select! {
                r = &mut prompt => break r,
                _ = tick.tick() => {
                    if let Err(e) = self.chat.typing(chat).await {
                        debug!("typing indicator failed: {e}");
                    }
                }
            }
        };
        match result {
            Err(f) => self.report(chat, &f).await,
            Ok((sid, PromptOutcome::Reply { stop_reason, text })) => {
                debug!("turn on {sid} ended: {stop_reason}");
                // Gate reports and other envelopes are unwrapped here; the
                // chat user sees the prose (issue #53 live feedback).
                let text = text.as_deref().map(sanitize_gate_report);
                let (shown, proposal) = split_reply(text.as_deref().unwrap_or(""));
                // A handle that fell back says so above the answer (#41).
                let notice = self.with(|i| {
                    i.chats
                        .get_mut(&chat)
                        .and_then(|r| r.fallback_notice.take())
                });
                if let Some(line) = notice {
                    self.say(chat, &line).await;
                }
                match shown.is_empty() {
                    true => {
                        self.say(chat, &reply_text(&stop_reason, None)).await;
                    }
                    false => {
                        self.say(chat, &reply_text(&stop_reason, Some(&shown)))
                            .await
                    }
                }
                if let Some(p) = proposal {
                    self.offer_suggestion(chat, &sid, p).await;
                }
            }
            Ok((sid, PromptOutcome::ApprovalRequired { approval })) => {
                self.present_approval(chat, &sid, approval).await;
            }
        }
    }

    /// The profile a chat session opens under, in precedence order: a chat
    /// binding (none exists yet), `tole.profile`, `tole.default_profile`,
    /// then tole's own default (`None`).
    /// The one transparency line per session-routing decision (INFO).
    fn route(&self, chat: ChatId, id: &str, state: RouteState, reason: RouteReason) {
        info!(
            "{}",
            route_line(
                chat,
                id,
                state,
                reason,
                self.settings.profile.is_none(),
                self.settings.resolve_profile(),
                None
            )
        );
    }

    /// The route line of a mention-routed decision (issue #41): one line in
    /// the kept format with `reason=mention`, the resolved profile and the
    /// handle appended.
    fn route_mention(
        &self,
        chat: ChatId,
        id: &str,
        state: RouteState,
        resolved: &Resolved,
        handle: &str,
    ) {
        info!(
            "{}",
            route_line(
                chat,
                id,
                state,
                RouteReason::Mention,
                resolved.profile().is_none(),
                resolved.profile(),
                Some(handle)
            )
        );
    }

    /// Fold a multi-mention message into ONE discussion run (issue #45, the
    /// tole #977 amendment): the resolved profiles of every mentioned handle
    /// form the participant set, the message without its handle tokens is
    /// the question. One attempt — a start failure is reported to the chat,
    /// never retried. The run is polled until it closes; the outcome is
    /// delivered in the chat it started from.
    async fn run_discussion(&self, chat: ChatId, text: &str, handles: &[Mention]) {
        let participants: Vec<String> = handles
            .iter()
            .map(|h| {
                mentions::resolve(
                    &h.handle,
                    &self.settings.mentions,
                    self.settings.resolve_profile(),
                )
                .profile()
                .unwrap_or("?")
                .to_owned()
            })
            .collect();
        let question = mentions::strip_handles(text);
        let criteria = self
            .settings
            .discussion_criteria
            .clone()
            .unwrap_or_else(|| vec![question.clone()]);
        let handles_line = handles
            .iter()
            .map(|h| h.handle.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let opened = self
            .tole
            .start_discussion(
                &question,
                &participants,
                &criteria,
                self.settings.discussion_budget_tokens.unwrap_or(0),
                self.settings.discussion_max_rounds,
            )
            .await;
        let open = match opened {
            Ok(o) => o,
            Err(e) => {
                warn!("discussion fold failed for @{handles_line}: {e}");
                self.say(
                    chat,
                    &format!(
                        "The discussion with {handles_line} could not start ({e}); nothing was retried."
                    ),
                )
                .await;
                return;
            }
        };
        info!(
            "{}",
            route_line(
                chat,
                &open.id,
                RouteState::New,
                RouteReason::Mention,
                false,
                participants.first().map(String::as_str),
                Some(&handles_line),
            )
        );
        let named = handles
            .iter()
            .map(|h| format!("@{}", h.handle))
            .collect::<Vec<_>>()
            .join(", ");
        self.say(
            chat,
            &format!("Discussing with {named} — I will report when it closes."),
        )
        .await;
        // Poll until the run closes; a typing tick keeps the chat alive.
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            match self.tole.discussion(&open.id).await {
                Ok(status) => {
                    if status.is_closed() {
                        let outcome = status
                            .outcome
                            .as_ref()
                            .map(render_outcome)
                            .unwrap_or_else(|| "nothing reported".to_owned());
                        self.say(
                            chat,
                            &format!("The discussion with {named} closed — {outcome}"),
                        )
                        .await;
                        return;
                    }
                }
                Err(e) => {
                    self.say(
                        chat,
                        &format!("I could not read the discussion state ({e}); use /status."),
                    )
                    .await;
                    return;
                }
            }
            if let Err(e) = self.chat.typing(chat).await {
                debug!("typing indicator failed: {e}");
            }
        }
    }

    /// The durable persona session for `(chat, handle)` (issue #41): the one
    /// the index remembers, or a new one under the resolved profile. The
    /// resolution order is tole #969's: explicit entry, identity, then the
    /// fallback profile with a notice line owed to the chat. Returns the
    /// session id, its profile (for a reopen) and the handle.
    async fn ensure_persona(
        &self,
        chat: ChatId,
        handle: &str,
    ) -> Result<(String, Option<String>, Option<String>), Fail> {
        let now = self.clock.now_ms();
        let (planned, existing, resolved) = self.with(|i| {
            let existing = i.index.persona(chat, handle);
            let resolved = mentions::resolve(
                handle,
                &self.settings.mentions,
                self.settings.resolve_profile(),
            );
            (
                plan_persona(existing),
                existing.map(|p| (p.session_id.clone(), p.profile.clone())),
                resolved,
            )
        });
        if let Some(line) = resolved.notice() {
            self.with(|i| i.chats.entry(chat).or_default().fallback_notice = Some(line.to_owned()));
        }
        match (planned, existing) {
            (Plan::Reuse, Some((id, profile))) => {
                let saved = self.with(|i| i.index.touch_persona(chat, handle, now));
                if let Err(e) = saved {
                    warn!("cannot save the session index: {e}");
                    return Err(Fail::State);
                }
                let resolved = match profile {
                    Some(ref p) if matches!(resolved, Resolved::Identity { .. }) => {
                        Resolved::Identity { profile: p.clone() }
                    }
                    _ => resolved,
                };
                self.route_mention(chat, &id, RouteState::Resumed, &resolved, handle);
                Ok((id, profile, Some(handle.to_owned())))
            }
            _ => {
                let opened = self
                    .tole
                    .create_session(resolved.profile(), self.settings.cwd.as_deref())
                    .await;
                let open = match opened {
                    Ok(o) => o,
                    Err(e) => {
                        return self
                            .fallback_from_missing_profile(chat, handle, &resolved, e)
                            .await
                    }
                };
                let id = open.session_id;
                let saved = self.with(|i| {
                    i.index
                        .record_persona(chat, handle, &id, resolved.profile(), now)
                });
                if let Err(e) = saved {
                    warn!("cannot save the session index: {e}");
                    return Err(Fail::State);
                }
                self.route_mention(chat, &id, RouteState::New, &resolved, handle);
                Ok((
                    id,
                    resolved.profile().map(str::to_owned),
                    Some(handle.to_owned()),
                ))
            }
        }
    }

    /// The serve-side open failed under an identity profile: that profile does
    /// not exist. Report it in the chat (audit) and fall back to the chat's
    /// fallback profile with the notice line (#41). Any other failure is
    /// reported as usual.
    async fn fallback_from_missing_profile(
        &self,
        chat: ChatId,
        handle: &str,
        resolved: &Resolved,
        e: ToleError,
    ) -> Result<(String, Option<String>, Option<String>), Fail> {
        let missing = matches!(resolved, Resolved::Identity { .. })
            && matches!(
                e,
                ToleError::NotFound(_) | ToleError::BadRequest(_) | ToleError::Conflict(_)
            );
        if !missing {
            return Err(e.into());
        }
        let profile = self.settings.resolve_profile().map(str::to_owned);
        warn!(
            "mention @{handle}: profile {} does not exist on serve ({e}); falling back to {}",
            resolved.profile().unwrap_or("?"),
            profile.as_deref().unwrap_or("tole-default")
        );
        let line = format!(
            "I have no profile for @{handle} ({}), so this went to the fallback profile ({}).",
            cap(&e.to_string(), 80),
            profile.as_deref().unwrap_or("tole-default")
        );
        self.with(|i| i.chats.entry(chat).or_default().fallback_notice = Some(line));
        let fallback = Resolved::Fallback {
            profile: profile.clone(),
            notice: String::new(),
        };
        let open = self
            .tole
            .create_session(profile.as_deref(), self.settings.cwd.as_deref())
            .await?;
        let now = self.clock.now_ms();
        let id = open.session_id;
        let saved = self.with(|i| {
            i.index
                .record_persona(chat, handle, &id, profile.as_deref(), now)
        });
        if let Err(e) = saved {
            warn!("cannot save the session index: {e}");
            return Err(Fail::State);
        }
        self.route_mention(chat, &id, RouteState::New, &fallback, handle);
        Ok((id, profile, Some(handle.to_owned())))
    }

    /// The session for this chat: reuse it, or open a new one when the rollover
    /// rule says so. The caller holds the chat's busy flag, so the plan sees
    /// no running turn and no pending approval.
    async fn ensure_session(&self, chat: ChatId) -> Result<String, Fail> {
        let now = self.clock.now_ms();
        let rollover_ms = self.settings.rollover.as_millis() as u64;
        let (planned, existing) = self.with(|i| {
            let existing = i.index.get(chat).map(|s| s.session_id.clone());
            let p = plan(i.index.get(chat), now, rollover_ms, false, false, false);
            (p, existing)
        });
        match (planned, existing) {
            (Plan::Reuse, Some(id)) => {
                let saved = self.with(|i| i.index.touch_owner_message(chat, now));
                if let Err(e) = saved {
                    warn!("cannot save the session index: {e}");
                    return Err(Fail::State);
                }
                self.route(chat, &id, RouteState::Resumed, RouteReason::First);
                Ok(id)
            }
            (Plan::NewSession { reason }, _) => {
                if matches!(reason, NewReason::Idle) {
                    self.say(
                        chat,
                        "Starting a new session after a long pause. Earlier context is not \
                         carried over.",
                    )
                    .await;
                }
                let why = match reason {
                    NewReason::Idle => RouteReason::Idle,
                    NewReason::Forced => RouteReason::Rollover,
                    NewReason::NoSession => RouteReason::First,
                };
                self.open_new(chat, why).await
            }
            (Plan::Reuse, None) => self.open_new(chat, RouteReason::First).await,
        }
    }

    async fn open_new(&self, chat: ChatId, reason: RouteReason) -> Result<String, Fail> {
        let open = self
            .tole
            .create_session(
                self.settings.resolve_profile(),
                self.settings.cwd.as_deref(),
            )
            .await?;
        let now = self.clock.now_ms();
        let id = open.session_id;
        let saved = self.with(|i| i.index.record_new_session(chat, &id, now));
        if let Err(e) = saved {
            warn!("cannot save the session index: {e}");
            return Err(Fail::State);
        }
        self.route(chat, &id, RouteState::New, reason);
        Ok(id)
    }

    /// Prompt; when tole no longer knows the session (it restarted), reopen it
    /// from its log, or start a fresh one when the log is gone too.
    async fn prompt_with_recovery(
        &self,
        chat: ChatId,
        session_id: &str,
        text: &str,
        profile: Option<&str>,
        persona: Option<&str>,
    ) -> Result<(String, PromptOutcome), Fail> {
        if let Some(guard) = &self.laya {
            match guard.classify(text).await {
                Ok(GuardVerdict::Allow) => {}
                Ok(GuardVerdict::Flag { injection, route }) => {
                    let safe_route: String = route
                        .chars()
                        .take(64)
                        .map(|c| if c.is_control() { '?' } else { c })
                        .collect();
                    let prompt_sha256 = prompt_prefix_sha256(text);
                    warn!(
                        "laya guard flag: injection={injection:.2} route={safe_route} prompt_sha256={prompt_sha256}"
                    );
                }
                Ok(GuardVerdict::Reject { injection }) => {
                    let prompt_sha256 = prompt_prefix_sha256(text);
                    warn!(
                        "laya guard reject: injection={injection:.2} prompt_sha256={prompt_sha256}"
                    );
                    return Err(Fail::GuardRejected { injection });
                }
                Err(e) => {
                    warn!("laya guard error (failing open): {e}");
                }
            }
        }
        match self.tole.prompt(session_id, text).await {
            Err(e) if is_unknown_session(&e) => {
                let sid = match self
                    .tole
                    .resume_session(session_id, profile, self.settings.cwd.as_deref())
                    .await
                {
                    Ok(open) => open.session_id,
                    Err(ToleError::NotFound(_)) => {
                        self.say(
                            chat,
                            "My previous session is gone, so I started a new one. Earlier context \
                             is not carried over.",
                        )
                        .await;
                        match persona {
                            None => self.open_new(chat, RouteReason::Fallback).await?,
                            Some(handle) => {
                                // A persona keeps its handle: the new session is
                                // recorded under it (issue #41).
                                let open = self
                                    .tole
                                    .create_session(profile, self.settings.cwd.as_deref())
                                    .await?;
                                let now = self.clock.now_ms();
                                let id = open.session_id;
                                let saved = self.with(|i| {
                                    i.index.record_persona(chat, handle, &id, profile, now)
                                });
                                if let Err(e) = saved {
                                    warn!("cannot save the session index: {e}");
                                    return Err(Fail::State);
                                }
                                id
                            }
                        }
                    }
                    Err(e) => return Err(e.into()),
                };
                if sid != session_id {
                    self.route(chat, &sid, RouteState::Resumed, RouteReason::Fallback);
                }
                let out = self.tole.prompt(&sid, text).await?;
                Ok((sid, out))
            }
            Err(e) => Err(e.into()),
            Ok(out) => Ok((session_id.to_owned(), out)),
        }
    }

    /// Offer a fallback-session proposal as a text suggestion with Accept and
    /// Dismiss buttons (issue #39). Anti-nag: one open suggestion per
    /// conversation, a dismissed topic is never proposed again there. Nothing
    /// opens here: the specialist session needs the Accept tap.
    async fn offer_suggestion(
        &self,
        chat: ChatId,
        session_id: &str,
        proposal: crate::escalation::Proposal,
    ) {
        let (open, dismissed) = self.with(|i| {
            let s = i.index.get(chat);
            (
                s.is_some_and(|s| s.suggestion.is_some()),
                s.map(|s| s.dismissed.clone()).unwrap_or_default(),
            )
        });
        let topic = proposal.topic.clone();
        let suggestion = match crate::escalation::resolve(
            Some(proposal),
            &self.settings.escalation_presets,
            open,
            &dismissed,
        ) {
            Ok(s) => s,
            Err(why) => {
                info!(
                    "{}",
                    escalation_line(chat, session_id, "suppressed", &topic, None)
                );
                debug!("escalation suggestion not shown: {why:?}");
                return;
            }
        };
        let prompt = self.with(|i| i.suggestion_buttons.prompt_for(chat, &suggestion));
        let Ok(message) = self.chat.send_approval(chat, &prompt).await else {
            warn!("could not show an escalation suggestion");
            return;
        };
        let saved = self.with(|i| {
            i.index.set_suggestion(chat, Some(suggestion.clone()))?;
            i.chats.entry(chat).or_default().suggestion = Some((suggestion.clone(), message));
            Ok::<(), crate::sessions::IndexError>(())
        });
        if let Err(e) = saved {
            warn!("cannot save the session index: {e}");
        }
        info!(
            "{}",
            escalation_line(
                chat,
                session_id,
                "suggested",
                &suggestion.topic,
                suggestion.preset.as_deref()
            )
        );
    }

    /// Accept: open the specialist session under the preset's profile and
    /// route the conversation to it. The chat stays on the fallback session
    /// until the tap: this is the only path that opens a specialist session.
    async fn accept_suggestion(&self, chat: ChatId, suggestion: Suggestion) {
        let profile = suggestion.preset.clone().or_else(|| {
            // No preset: the first handle names the specialist profile.
            suggestion.handles.first().cloned()
        });
        let opened = self
            .tole
            .create_session(profile.as_deref(), self.settings.cwd.as_deref())
            .await;
        match opened {
            Ok(open) => {
                let now = self.clock.now_ms();
                let saved = self.with(|i| {
                    i.index.record_new_session(chat, &open.session_id, now)?;
                    i.index.set_suggestion(chat, None)?;
                    i.chats.entry(chat).or_default().suggestion = None;
                    Ok::<(), crate::sessions::IndexError>(())
                });
                if let Err(e) = saved {
                    warn!("cannot save the session index: {e}");
                }
                self.route(
                    chat,
                    &open.session_id,
                    RouteState::New,
                    RouteReason::Escalation,
                );
                self.say(
                    chat,
                    "Escalation accepted: the specialist session is open. Send your message.",
                )
                .await;
            }
            Err(e) => self.report(chat, &Fail::Tole(e)).await,
        }
    }

    /// Dismiss: clear the suggestion, remember the topic (never proposed
    /// again in this conversation), log it.
    fn dismiss_suggestion(&self, chat: ChatId, session_id: &str, topic: &str) {
        let saved = self.with(|i| {
            i.index.dismiss_suggestion(chat)?;
            i.chats.entry(chat).or_default().suggestion = None;
            Ok::<(), crate::sessions::IndexError>(())
        });
        if let Err(e) = saved {
            warn!("cannot save the session index: {e}");
        }
        info!(
            "{}",
            escalation_line(chat, session_id, "dismissed", topic, None)
        );
    }

    async fn present_approval(&self, chat: ChatId, sid: &str, approval: Option<ApprovalRow>) {
        // Without a row the server says the request is already decided; an
        // unrelated pending row of the session is never shown in its place.
        match approval {
            Some(row) => self.show_approval(chat, sid, &row).await,
            None => {
                self.say(
                    chat,
                    "The approval request expired before I could show it. Send your message \
                     again.",
                )
                .await
            }
        }
    }

    /// Show the buttons. If they cannot be shown, deny: an approval nobody can
    /// answer must not stay open.
    async fn show_approval(&self, chat: ChatId, sid: &str, row: &ApprovalRow) {
        let now = self.clock.now_ms();
        let prompt = self.with(|i| i.buttons.prompt_for(chat, row, now));
        match self.chat.send_approval(chat, &prompt).await {
            Ok(message) => {
                self.with(|i| {
                    i.chats.entry(chat).or_default().pending = Some(Pending {
                        approval_id: row.id.clone(),
                        session_id: sid.to_owned(),
                        tool: row.tool.clone(),
                        message,
                    });
                });
            }
            Err(e) => {
                warn!("could not show an approval, denying it: {e}");
                if let Err(e) = self.tole.decide(&row.id, Decision::Deny).await {
                    warn!("could not deny the approval: {e}");
                }
            }
        }
    }

    async fn on_callback(&self, chat: ChatId, user: UserId, callback_id: &str, data: &str) {
        let answer = |text: Option<&'static str>| async move {
            if let Err(e) = self.chat.answer_callback(callback_id, text).await {
                debug!("could not answer a button press: {e}");
            }
        };
        if !self.with(|i| i.auth.is_authorized(user)) {
            return answer(None).await;
        }
        // Escalation buttons carry their own `e` prefix (issue #39).
        if data.starts_with('e') {
            let press = self.with(|i| i.suggestion_buttons.resolve(chat, data));
            return match press {
                SuggestionPress::Unknown => {
                    answer(Some("This suggestion is no longer open.")).await
                }
                SuggestionPress::Accept => {
                    let taken = self.with(|i| {
                        let run = i.chats.get_mut(&chat)?;
                        let (s, message) = run.suggestion.take()?;
                        run.busy = true;
                        Some((s, message, i.index.get(chat).map(|x| x.session_id.clone())))
                    });
                    let Some((s, message, sid)) = taken else {
                        self.with(|i| i.chats.entry(chat).or_default().busy = false);
                        return answer(Some("This suggestion is no longer open.")).await;
                    };
                    answer(Some("Accepted")).await;
                    let sid = sid.unwrap_or_default();
                    let _ = self
                        .chat
                        .finish_approval(message, "Escalation: accepted.")
                        .await;
                    info!(
                        "{}",
                        escalation_line(chat, &sid, "accepted", &s.topic, s.preset.as_deref())
                    );
                    self.accept_suggestion(chat, s).await;
                    self.with(|i| i.chats.entry(chat).or_default().busy = false);
                }
                SuggestionPress::Dismiss => {
                    let taken = self.with(|i| {
                        let run = i.chats.get_mut(&chat)?;
                        let (s, message) = run.suggestion.take()?;
                        Some((s, message, i.index.get(chat).map(|x| x.session_id.clone())))
                    });
                    let Some((s, message, sid)) = taken else {
                        return answer(Some("This suggestion is no longer open.")).await;
                    };
                    let sid = sid.unwrap_or_default();
                    let _ = self
                        .chat
                        .finish_approval(message, "Escalation: dismissed.")
                        .await;
                    answer(Some("Dismissed")).await;
                    let topic = s.topic;
                    self.dismiss_suggestion(chat, &sid, &topic);
                }
            };
        }
        let now = self.clock.now_ms();
        match self.with(|i| i.buttons.resolve(chat, data, now)) {
            Resolve::Decide {
                approval_id,
                decision,
            } => {
                // The chat stays busy from the take until apply_decision ends,
                // so no message can slip in between the press and the watch.
                let taken = self.with(|i| {
                    let run = i.chats.get_mut(&chat)?;
                    let p = run.pending.take_if(|p| p.approval_id == approval_id)?;
                    run.busy = true;
                    Some(p)
                });
                let Some(p) = taken else {
                    return answer(Some("That request is no longer pending.")).await;
                };
                answer(Some(match decision {
                    Decision::Allow => "Allowed",
                    Decision::Deny => "Denied",
                }))
                .await;
                self.apply_decision(chat, p, decision).await;
            }
            Resolve::Expired { approval_id } => {
                answer(Some("This approval expired and was denied.")).await;
                self.deny_pending(chat, &approval_id).await;
            }
            Resolve::Unknown => answer(Some("This button is no longer valid.")).await,
            Resolve::WrongChat => answer(None).await,
        }
    }

    /// Deny the approval whose button was pressed after its window closed. The
    /// chat's pending entry is dropped only when it is that same approval.
    async fn deny_pending(&self, chat: ChatId, approval_id: &str) {
        let denied = self.deny_by_id(approval_id).await;
        let taken = self.with(|i| {
            i.chats
                .get_mut(&chat)
                .and_then(|r| r.pending.take_if(|p| p.approval_id == approval_id))
        });
        let Some(p) = taken else { return };
        let note = if denied {
            format!("{}: not answered in time, denied.", cap(&p.tool, 60))
        } else {
            format!("{}: not answered in time.", cap(&p.tool, 60))
        };
        if let Err(e) = self.chat.finish_approval(p.message, &note).await {
            debug!("could not update an expired approval message: {e}");
        }
        if denied {
            self.say(
                chat,
                "That approval was not answered in time and was denied. Send your message again \
                 if you still want it.",
            )
            .await;
        } else {
            self.say(chat, DENY_NOT_RECORDED).await;
        }
    }

    /// Apply a pressed decision. The caller set the chat busy; every exit
    /// clears it.
    async fn apply_decision(&self, chat: ChatId, p: Pending, decision: Decision) {
        self.apply_decision_inner(chat, p, decision).await;
        self.with(|i| i.chats.entry(chat).or_default().busy = false);
    }

    /// Ids of the session's pending approvals, best effort.
    async fn pending_ids(&self, sid: &str) -> Vec<String> {
        match self.tole.approvals(Some(sid)).await {
            Ok(rows) => rows
                .into_iter()
                .filter(|r| r.status == ApprovalStatus::Pending)
                .map(|r| r.id)
                .collect(),
            Err(e) => {
                debug!("could not read the open approvals: {e}");
                Vec::new()
            }
        }
    }

    async fn apply_decision_inner(&self, chat: ChatId, p: Pending, decision: Decision) {
        // The log position and the open approvals before the decision: an
        // allow resumes the turn, and the answer is whatever the assistant
        // writes after this point; rows already open are not its requests.
        let mut baseline = None;
        let mut ignore = vec![p.approval_id.clone()];
        if decision == Decision::Allow {
            for attempt in 0..BASELINE_TRIES {
                if attempt > 0 {
                    tokio::time::sleep(self.settings.poll_interval).await;
                }
                match self.tole.entries(&p.session_id, 0, 1).await {
                    Ok(page) => {
                        baseline = Some(page.last_seq);
                        break;
                    }
                    Err(e) => debug!("baseline read failed: {e}"),
                }
            }
            ignore.extend(self.pending_ids(&p.session_id).await);
        }
        let label = match decision {
            Decision::Allow => "allowed",
            Decision::Deny => "denied",
        };
        match self.tole.decide(&p.approval_id, decision).await {
            Ok(ack) if !decision_applied(decision, &ack.status) => {
                // tole answers with the row's existing status when the request
                // had already closed (expired or decided elsewhere): nothing ran.
                let status = cap(&ack.status, 20);
                let note = format!("{}: already {status}.", cap(&p.tool, 60));
                let _ = self.chat.finish_approval(p.message, &note).await;
                let text = format!(
                    "That approval was already {status} when your decision arrived, so nothing \
                     was changed. Send your message again if you still want it."
                );
                self.say(chat, &text).await;
            }
            Ok(_) => {
                let note = format!("{}: {label}.", cap(&p.tool, 60));
                if let Err(e) = self.chat.finish_approval(p.message, &note).await {
                    debug!("could not update the approval message: {e}");
                }
                match decision {
                    Decision::Deny => {
                        self.say(chat, "Denied. That action will not run.").await;
                    }
                    Decision::Allow => {
                        self.watch_resume(chat, &p.session_id, baseline, &ignore)
                            .await;
                    }
                }
            }
            Err(ToleError::NotFound(_)) => {
                let note = format!("{}: no longer pending.", cap(&p.tool, 60));
                let _ = self.chat.finish_approval(p.message, &note).await;
                self.say(chat, "That approval is gone (it may have expired).")
                    .await;
            }
            Err(e) => {
                warn!("could not record the decision: {e}");
                if decision == Decision::Allow && e.is_retryable() {
                    self.after_ambiguous_allow(chat, p, baseline, &ignore).await;
                } else {
                    let note = format!("{}: not recorded.", cap(&p.tool, 60));
                    let _ = self.chat.finish_approval(p.message, &note).await;
                    let text = if decision == Decision::Deny {
                        DENY_NOT_RECORDED
                    } else {
                        "I could not record your decision. The request stays unanswered and \
                         will be denied when it expires."
                    };
                    self.say(chat, text).await;
                    if decision == Decision::Deny {
                        self.with(|i| {
                            if i.retry_deny.len() < MAX_RETRY_DENY
                                && !i.retry_deny.contains(&p.approval_id)
                            {
                                i.retry_deny.push(p.approval_id.clone());
                            }
                        });
                    }
                }
            }
        }
    }

    /// The allow call failed in a way that may still have been applied: read
    /// the approval back to learn the real state.
    async fn after_ambiguous_allow(
        &self,
        chat: ChatId,
        p: Pending,
        baseline: Option<u64>,
        ignore: &[String],
    ) {
        let state = match self.tole.approvals(Some(&p.session_id)).await {
            Ok(rows) => rows
                .into_iter()
                .find(|r| r.id == p.approval_id)
                .map(|r| (r.status == ApprovalStatus::Approved, r)),
            Err(e) => {
                debug!("could not re-read the approval: {e}");
                None
            }
        };
        match state {
            Some((true, _)) => {
                // The verdict took effect but the answer was lost or tole could
                // not write its audit record, in which case it did not start the
                // resume. The same verdict again finishes that (tole acts on a
                // decision once, so it cannot run the action twice); whatever it
                // answers, watching the session tells the rest.
                if let Err(e) = self.tole.decide(&p.approval_id, Decision::Allow).await {
                    debug!("retrying the allow failed: {e}");
                }
                let note = format!("{}: allowed.", cap(&p.tool, 60));
                let _ = self.chat.finish_approval(p.message, &note).await;
                self.watch_resume(chat, &p.session_id, baseline, ignore)
                    .await;
            }
            Some((false, row)) if row.status == ApprovalStatus::Pending => {
                let note = format!("{}: not recorded.", cap(&p.tool, 60));
                let _ = self.chat.finish_approval(p.message, &note).await;
                self.say(
                    chat,
                    "Your Allow was not recorded. Press Allow or Deny again.",
                )
                .await;
                self.show_approval(chat, &p.session_id, &row).await;
            }
            _ => {
                let note = format!("{}: state unknown.", cap(&p.tool, 60));
                let _ = self.chat.finish_approval(p.message, &note).await;
                self.say(
                    chat,
                    "I could not tell whether your Allow was recorded. The state is unknown; \
                     check /status.",
                )
                .await;
            }
        }
    }

    /// After an allow: wait for the resumed turn, then deliver its answer, or
    /// show the next approval if the turn stopped on one.
    ///
    /// Without the receiver the session is polled every `poll_interval`. With
    /// it, a verified event wakes the wait: an announced approval is shown, a
    /// `turn_finished` past the baseline ends it with one log read. If none
    /// arrives, the same polls run every `fallback_poll` instead.
    async fn watch_resume(
        &self,
        chat: ChatId,
        sid: &str,
        baseline: Option<u64>,
        ignore: &[String],
    ) {
        let mut w = Watch {
            started: Instant::now(),
            cursor: baseline,
            seen_busy: false,
            last_text: None,
        };
        let mut wake = self.notify.as_ref().map(|h| h.subscribe());
        let poll_every = self
            .notify
            .as_ref()
            .map_or(self.settings.poll_interval, |h| {
                h.fallback_poll().max(self.settings.poll_interval)
            });
        let mut next_poll = w.started + poll_every;
        // The position of the last hint tried, so a failed one is not retried
        // in a loop; a newer event still is.
        let mut tried: Option<(u64, u64, u64)> = None;
        loop {
            if let Some(row) = self.notified_approval(sid, ignore) {
                return self.show_approval(chat, sid, &row).await;
            }
            if let Some(t) = self.new_turn_end(sid, baseline, ignore) {
                if tried != Some(t.position()) {
                    tried = Some(t.position());
                    if let Hint::Done = self.finish_from_hint(chat, sid, &mut w, ignore, &t).await {
                        return;
                    }
                }
            }
            if Instant::now() >= next_poll {
                next_poll = Instant::now() + poll_every;
                if self.poll_round(chat, sid, &mut w, ignore).await {
                    return;
                }
            }
            if w.started.elapsed() >= self.settings.watch_timeout {
                return self
                    .say(
                        chat,
                        "No result yet after a long wait. Check /status; the turn may still be \
                         running.",
                    )
                    .await;
            }
            // A recorded event ends the wait early; the next poll is the
            // fallback when none arrives. The overall limit is never overslept.
            let until = tokio::time::Instant::from_std(
                next_poll.min(w.started + self.settings.watch_timeout),
            );
            match wake.as_mut() {
                Some(rx) => {
                    tokio::select! {
                        _ = tokio::time::sleep_until(until) => {}
                        _ = rx.changed() => {}
                    }
                }
                None => tokio::time::sleep_until(until).await,
            }
        }
    }

    /// One round of the polling path: open approvals, status, then the log.
    /// True when the chat got its answer, its next approval or an error.
    async fn poll_round(&self, chat: ChatId, sid: &str, w: &mut Watch, ignore: &[String]) -> bool {
        match self.next_pending(sid, ignore).await {
            Ok(Some(row)) => {
                self.show_approval(chat, sid, &row).await;
                return true;
            }
            Ok(None) => {}
            Err(e) if e.is_retryable() => debug!("transient error while watching: {e}"),
            Err(e) => {
                self.report(chat, &Fail::Tole(e)).await;
                return true;
            }
        }
        // Status first, then the log: when the status says idle, the log
        // read that follows already holds the final answer.
        let busy = match self.tole.status(sid).await {
            Ok(st) => st.busy,
            Err(e) if e.is_retryable() => {
                debug!("transient error while watching: {e}");
                true
            }
            Err(e) => {
                self.report(chat, &Fail::Tole(e)).await;
                return true;
            }
        };
        if let Some(c) = w.cursor {
            // While busy one page per poll is enough; once idle, read on
            // until the end so the last answer is not a mid-turn one.
            match self.read_log(sid, c, busy).await {
                Ok((at, text)) => {
                    w.cursor = Some(at);
                    if text.is_some() {
                        w.last_text = text;
                    }
                }
                Err(e) if e.is_retryable() => debug!("transient error while reading: {e}"),
                Err(e) => {
                    self.report(chat, &Fail::Tole(e)).await;
                    return true;
                }
            }
        }
        if busy {
            w.seen_busy = true;
            return false;
        }
        if w.last_text.is_none() && !w.seen_busy && w.started.elapsed() < self.settings.resume_grace
        {
            return false;
        }
        // The turn may have parked on another approval in the instant
        // between the two reads above. An announced one comes first.
        if let Some(row) = self.notified_approval(sid, ignore) {
            self.show_approval(chat, sid, &row).await;
            return true;
        }
        if let Ok(Some(row)) = self.next_pending(sid, ignore).await {
            self.show_approval(chat, sid, &row).await;
            return true;
        }
        let fallback = match (w.last_text.as_ref(), w.cursor) {
            (Some(_), _) => None,
            (None, None) => Some(
                "The action was allowed and is running or done, but I could \
                 not read its answer. Use /status.",
            ),
            (None, Some(_)) => Some("The action finished without a text answer."),
        };
        match fallback {
            Some(m) => self.say(chat, m).await,
            None => {
                let t = w.last_text.take().unwrap_or_default();
                let (shown, proposal) = split_reply(&t);
                match shown.is_empty() {
                    true => self.say(chat, &reply_text("end_turn", None)).await,
                    false => self.say(chat, &reply_text("end_turn", Some(&shown))).await,
                }
                if let Some(p) = proposal {
                    self.offer_suggestion(chat, sid, p).await;
                }
            }
        }
        true
    }

    /// Read the log after `from`: one page when `one_page`, else up to the
    /// end. Returns the new cursor and the last assistant text seen.
    async fn read_log(
        &self,
        sid: &str,
        from: u64,
        one_page: bool,
    ) -> Result<(u64, Option<String>), ToleError> {
        let mut at = from;
        let mut text = None;
        for _ in 0..MAX_IDLE_PAGES {
            let page = self.tole.entries(sid, at, 100).await?;
            for e in &page.entries {
                if let Some(("assistant", t)) = e.message() {
                    text = Some(sanitize_gate_report(t));
                }
            }
            let next = page.next_after.max(at);
            let more = page.has_more && next > at;
            at = next;
            if one_page || !more {
                break;
            }
        }
        Ok((at, text))
    }

    /// The recorded turn end of `sid` when it belongs to the resumed leg.
    /// Without a baseline there is no cursor to judge it by: the polls decide.
    fn new_turn_end(
        &self,
        sid: &str,
        baseline: Option<u64>,
        ignore: &[String],
    ) -> Option<TurnFinished> {
        let t = self.notify.as_ref()?.latest_turn(sid)?;
        is_new_turn_end(&t, baseline?, ignore).then_some(t)
    }

    /// Act on a `turn_finished` hint: one log read from the cursor for a
    /// completed turn, the approval for a parked one, a fixed line otherwise.
    ///
    /// The read continues from the cursor the fallback polls advanced, so the
    /// answer may already have been read by a poll that ran while the turn was
    /// still busy: that text (`w.last_text`) is the answer when the read finds
    /// no newer one.
    async fn finish_from_hint(
        &self,
        chat: ChatId,
        sid: &str,
        w: &mut Watch,
        ignore: &[String],
        t: &TurnFinished,
    ) -> Hint {
        match t.status {
            TurnStatus::Completed => {
                let Some(from) = w.cursor else {
                    return Hint::Fallback;
                };
                match self.read_log(sid, from, false).await {
                    Ok((at, text)) => {
                        w.cursor = Some(at);
                        match text.or_else(|| w.last_text.take()) {
                            Some(text) => {
                                let (shown, proposal) = split_reply(&text);
                                match shown.is_empty() {
                                    true => self.say(chat, &reply_text("end_turn", None)).await,
                                    false => {
                                        self.say(chat, &reply_text("end_turn", Some(&shown))).await
                                    }
                                }
                                if let Some(p) = proposal {
                                    self.offer_suggestion(chat, sid, p).await;
                                }
                            }
                            None => {
                                self.say(chat, "The action finished without a text answer.")
                                    .await
                            }
                        }
                    }
                    Err(e) => {
                        debug!("could not read the answer after a turn event: {e}");
                        return Hint::Fallback;
                    }
                }
                Hint::Done
            }
            TurnStatus::ApprovalPending => {
                if let Some(row) = self.notified_approval(sid, ignore) {
                    self.show_approval(chat, sid, &row).await;
                    return Hint::Done;
                }
                match self.next_pending(sid, ignore).await {
                    Ok(Some(row)) => {
                        self.show_approval(chat, sid, &row).await;
                        Hint::Done
                    }
                    // Not open (yet, or any more): the polls decide.
                    Ok(None) => Hint::Fallback,
                    Err(e) => {
                        debug!("could not read the approval after a turn event: {e}");
                        Hint::Fallback
                    }
                }
            }
            status => match turn_end_text(status, t.code) {
                Some(line) => {
                    self.say(chat, line).await;
                    Hint::Done
                }
                None => Hint::Fallback,
            },
        }
    }

    /// An approval of the session that a verified webhook announced.
    fn notified_approval(&self, sid: &str, ignore: &[String]) -> Option<ApprovalRow> {
        self.notify
            .as_ref()?
            .take_requested(sid, ignore, self.clock.now_ms())
    }

    /// The first pending approval of the session that is not in `ignore`.
    async fn next_pending(
        &self,
        sid: &str,
        ignore: &[String],
    ) -> Result<Option<ApprovalRow>, ToleError> {
        Ok(self
            .tole
            .approvals(Some(sid))
            .await?
            .into_iter()
            .find(|r| r.status == ApprovalStatus::Pending && !ignore.contains(&r.id)))
    }

    async fn cmd_new(&self, chat: ChatId) {
        let allowed = self.with(|i| {
            let run = i.chats.entry(chat).or_default();
            if can_force_new(run.busy || run.pending.is_some()) {
                run.busy = true;
                true
            } else {
                false
            }
        });
        if !allowed {
            return self
                .say(
                    chat,
                    "Finish or /cancel the running work before starting a new session.",
                )
                .await;
        }
        let result = self.open_new(chat, RouteReason::Rollover).await;
        self.with(|i| i.chats.entry(chat).or_default().busy = false);
        match result {
            Ok(_) => self.say(chat, "Started a new session.").await,
            Err(f) => self.report(chat, &f).await,
        }
    }

    async fn cmd_cancel(&self, chat: ChatId) {
        let (session, pending) = self.with(|i| {
            (
                i.index.get(chat).map(|s| s.session_id.clone()),
                i.chats.get_mut(&chat).and_then(|r| r.pending.take()),
            )
        });
        if let Some(p) = pending {
            let denied = self.deny_by_id(&p.approval_id).await;
            let note = if denied {
                format!("{}: denied (cancelled).", cap(&p.tool, 60))
            } else {
                format!("{}: cancelled.", cap(&p.tool, 60))
            };
            let _ = self.chat.finish_approval(p.message, &note).await;
            if denied {
                return self
                    .say(chat, "Cancelled. The pending action was denied.")
                    .await;
            }
            return self.say(chat, DENY_NOT_RECORDED).await;
        }
        match session {
            None => self.say(chat, "Nothing to cancel.").await,
            Some(sid) => match self.tole.cancel(&sid).await {
                Ok(()) => self.say(chat, "Cancel requested.").await,
                Err(ToleError::NotFound(_)) => self.say(chat, "Nothing is running.").await,
                Err(e) => self.report(chat, &Fail::Tole(e)).await,
            },
        }
    }

    async fn cmd_status(&self, chat: ChatId) {
        let (session, pending) = self.with(|i| {
            (
                i.index.get(chat).map(|s| s.session_id.clone()),
                i.chats
                    .get(&chat)
                    .and_then(|r| r.pending.as_ref().map(|p| p.tool.clone())),
            )
        });
        let Some(sid) = session else {
            return self
                .say(chat, "No session yet. Send a message to start one.")
                .await;
        };
        match self.tole.status(&sid).await {
            Ok(st) => {
                let entries = st
                    .entries
                    .map_or_else(|| "unknown".to_owned(), |n| n.to_string());
                let mut msg = format!(
                    "Session {sid}: {} ({entries} entries).",
                    if st.busy { "working" } else { "idle" }
                );
                if let Some(tool) = pending {
                    msg.push_str(&format!(
                        " Waiting for your decision on {}.",
                        cap(&tool, 60)
                    ));
                }
                self.say(chat, &msg).await;
            }
            Err(e) => self.report(chat, &Fail::Tole(e)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_line_names_state_reason_and_the_resolved_profile() {
        let l = |state, reason, fallback, profile| {
            route_line(ChatId(7), "s-1", state, reason, fallback, profile, None)
        };
        assert_eq!(
            l(RouteState::New, RouteReason::First, true, None),
            "route: chat=7 session=s-1 state=new reason=first fallback=true profile=tole-default"
        );
        assert_eq!(
            l(RouteState::New, RouteReason::First, false, Some("main")),
            "route: chat=7 session=s-1 state=new reason=first fallback=false profile=main"
        );
        assert_eq!(
            l(
                RouteState::Resumed,
                RouteReason::Idle,
                true,
                Some("someone")
            ),
            "route: chat=7 session=s-1 state=resumed reason=idle fallback=true profile=someone"
        );
        assert_eq!(
            l(RouteState::Resumed, RouteReason::Fallback, true, None),
            "route: chat=7 session=s-1 state=resumed reason=fallback fallback=true \
             profile=tole-default"
        );
        for (r, word) in [
            (RouteReason::First, "first"),
            (RouteReason::Idle, "idle"),
            (RouteReason::Rollover, "rollover"),
            (RouteReason::Fallback, "fallback"),
        ] {
            assert!(l(RouteState::New, r, true, None).contains(&format!("reason={word} ")));
        }
    }

    #[test]
    fn a_mention_route_line_appends_the_handle() {
        assert_eq!(
            route_line(
                ChatId(7),
                "s-2",
                RouteState::New,
                RouteReason::Mention,
                false,
                Some("market-research"),
                Some("market-research")
            ),
            "route: chat=7 session=s-2 state=new reason=mention fallback=false \
             profile=market-research mention=market-research"
        );
    }

    #[test]
    fn resolve_profile_prefers_profile_over_the_default() {
        let mut s = AppSettings::default();
        assert_eq!(s.resolve_profile(), None);
        s.default_profile = Some("someone".into());
        assert_eq!(s.resolve_profile(), Some("someone"));
        s.profile = Some("main".into());
        assert_eq!(s.resolve_profile(), Some("main"));
    }

    #[test]
    fn only_a_matching_status_counts_as_applied() {
        assert!(decision_applied(Decision::Allow, "approved"));
        assert!(!decision_applied(Decision::Allow, "expired"));
        assert!(!decision_applied(Decision::Allow, "denied"));
        assert!(decision_applied(Decision::Deny, "denied"));
        assert!(decision_applied(Decision::Deny, "expired"));
        assert!(!decision_applied(Decision::Deny, "approved"));
    }

    #[test]
    fn turn_end_lines_are_fixed_and_cover_every_word() {
        use TurnStatus as S;
        for st in [
            S::Cancelled,
            S::Detached,
            S::BudgetExhausted,
            S::Failed,
            S::Blocked,
        ] {
            assert!(turn_end_text(st, None).is_some(), "{st:?}");
            assert!(turn_end_text(st, Some(TurnCode::Other)).is_some(), "{st:?}");
        }
        for st in [S::Completed, S::ApprovalPending, S::Other] {
            assert_eq!(turn_end_text(st, None), None, "{st:?}");
        }
        assert!(turn_end_text(S::Failed, Some(TurnCode::Provider))
            .unwrap()
            .contains("provider"));
    }

    #[test]
    fn only_a_turn_end_past_the_baseline_is_new() {
        let t = |seq, status, approval: Option<&str>| TurnFinished {
            session_id: "s".into(),
            status,
            code: None,
            last_seq: seq,
            at: 0,
            settle: 1,
            approval_id: approval.map(str::to_owned),
        };
        let ignore = vec!["apr-1".to_owned()];
        assert!(is_new_turn_end(
            &t(6, TurnStatus::Completed, None),
            5,
            &ignore
        ));
        assert!(!is_new_turn_end(
            &t(4, TurnStatus::Completed, None),
            5,
            &ignore
        ));
        // The leg that stopped on the approval just decided is stale.
        let parked = t(5, TurnStatus::ApprovalPending, Some("apr-1"));
        assert!(!is_new_turn_end(&parked, 5, &ignore));
        // A resumed leg that failed before appending settles at the baseline.
        assert!(is_new_turn_end(&t(5, TurnStatus::Failed, None), 5, &ignore));
        let other = t(5, TurnStatus::ApprovalPending, Some("apr-2"));
        assert!(is_new_turn_end(&other, 5, &ignore));
    }

    #[test]
    fn commands_are_recognized() {
        assert!(matches!(parse_command("/new"), Some(Command::New)));
        assert!(matches!(
            parse_command("  /CANCEL now"),
            Some(Command::Cancel)
        ));
        assert!(matches!(parse_command("/start"), Some(Command::Help)));
        assert!(matches!(parse_command("/nope"), Some(Command::Unknown)));
        assert!(parse_command("hello /new").is_none());
    }

    #[test]
    fn unknown_session_covers_the_real_servers_500() {
        assert!(is_unknown_session(&ToleError::NotFound("x".into())));
        assert!(is_unknown_session(&ToleError::Server(
            "unknown session: srv-1".into()
        )));
        assert!(!is_unknown_session(&ToleError::Server("boom".into())));
        assert!(!is_unknown_session(&ToleError::Busy));
    }

    #[test]
    fn reply_text_falls_back_by_stop_reason() {
        assert_eq!(reply_text("end_turn", Some("hi")), "hi");
        assert_eq!(reply_text("cancelled", None), "Cancelled.");
        assert_eq!(reply_text("end_turn", Some("  ")), "Done (no text answer).");
        assert!(reply_text("refusal", None).contains("refusal"));
    }

    #[test]
    fn cap_collapses_whitespace_and_truncates_on_char_boundaries() {
        assert_eq!(cap("a \n b", 10), "a b");
        assert_eq!(cap("ééééé", 3), "ééé...");
    }

    #[test]
    fn error_text_never_echoes_transport_details() {
        let t = tole_error_text(&ToleError::Transport("http://x/secret".into()));
        assert!(!t.contains("secret"));
    }
}

#[cfg(test)]
mod render_outcome_tests {
    use super::*;

    #[test]
    fn a_report_field_is_the_summary_the_reader_sees() {
        let o = serde_json::json!({"report": "use postgres", "rounds": 1});
        assert_eq!(render_outcome(&o), "use postgres");
    }

    #[test]
    fn an_object_without_a_report_renders_one_line_per_field() {
        let o = serde_json::json!({"verdict": "go", "tokens": 3204});
        // serde_json maps are sorted, so fields come out alphabetical.
        assert_eq!(render_outcome(&o), "• tokens: 3204\n• verdict: go");
    }

    #[test]
    fn scalars_and_nested_values_still_render_something_readable() {
        assert_eq!(render_outcome(&serde_json::json!("plain")), "plain");
        assert!(render_outcome(&serde_json::json!([1, 2])).contains("1"));
        assert_eq!(render_outcome(&serde_json::json!(null)), "null");
    }
}
