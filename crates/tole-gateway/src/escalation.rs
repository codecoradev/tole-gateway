//! Escalation suggestions from the default (fallback) session flow (issue #39).
//!
//! Contract:
//!
//! - A suggestion is TEXT from the fallback session's reply: a last line
//!   `escalate: topic=<slug>; handles=<@a,@b>; rationale=<text>; preset=<name>;
//!   budget=<n>` ([`parse_proposal`]). The gateway strips it from the reply.
//! - Presets are config data: a `preset` that is not configured rejects the
//!   whole suggestion (never model-invented); a configured one supplies the
//!   handles and the budget.
//! - Nothing opens before the owner presses Accept. Dismiss clears and is
//!   logged. Anti-nag: one open suggestion per conversation (scope: the
//!   chat's session id); a dismissed topic is not proposed again there.
//! - Buttons use the same short-token scheme as approvals, with an `e` prefix
//!   so a press can never resolve to an approval and vice versa.
//! - Pure and unit tested; no I/O.

use std::collections::VecDeque;

use crate::channel::{ApprovalPrompt, Button, ChatId};
use crate::config::EscalationPreset;

/// Longest rationale shown, in characters.
pub const MAX_RATIONALE_CHARS: usize = 300;
/// Longest topic, in characters (the profile name rule).
pub const MAX_TOPIC_CHARS: usize = 64;
/// Live suggestion prompts kept; the oldest is dropped beyond this.
pub const MAX_LIVE: usize = 64;

/// The proposal as the fallback session wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    /// The topic, `[a-z0-9_-]{1,64}`; the anti-nag key.
    pub topic: String,
    /// Handles named in the text (ignored when a preset applies).
    pub handles: Vec<String>,
    /// Why, in one line.
    pub rationale: String,
    /// The preset name, when one applies.
    pub preset: Option<String>,
    /// Budget estimate named in the text (ignored when a preset applies).
    pub budget: Option<u64>,
}

/// The suggestion shown to the owner: everything resolved from config.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Suggestion {
    /// The topic (anti-nag key).
    pub topic: String,
    /// The handles of the specialist.
    pub handles: Vec<String>,
    /// Why, one line.
    pub rationale: String,
    /// The configured preset, when one applies.
    pub preset: Option<String>,
    /// Budget estimate of the specialist session.
    pub budget: Option<u64>,
}

/// Why a proposal is not shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The text carries no proposal.
    None,
    /// Malformed or incomplete.
    Malformed,
    /// The preset is not configured: never model-invented.
    UnknownPreset,
    /// A suggestion is already open in this conversation.
    AlreadyOpen,
    /// The topic was dismissed in this conversation.
    Dismissed,
}

/// Split a reply into what to show and the proposal it carries, if any.
/// A proposal is the last non-empty line of the reply and starts with
/// `escalate:`; it is removed from the shown text.
pub fn split_reply(reply: &str) -> (String, Option<Proposal>) {
    let mut lines: Vec<&str> = reply.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let Some(last) = lines.last() else {
        return (String::new(), None);
    };
    let Some(body) = last.trim().strip_prefix("escalate:") else {
        return (reply.to_owned(), None);
    };
    lines.pop();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    (lines.join("\n"), parse_proposal(body))
}

/// `topic=<slug>; handles=<a,b>; rationale=<text>; preset=<name>; budget=<n>`.
/// `topic` and at least one of `handles` / `preset` are required.
pub fn parse_proposal(body: &str) -> Option<Proposal> {
    let mut topic = None;
    let mut handles = Vec::new();
    let mut rationale = String::new();
    let mut preset = None;
    let mut budget = None;
    for part in body.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (key, value) = part.split_once('=')?;
        let key = key.trim();
        let value = value.trim();
        match key {
            "topic" if topic.is_none() => topic = Some(value.to_owned()),
            "handles" if handles.is_empty() => {
                handles = value
                    .split(',')
                    .map(str::trim)
                    .filter(|h| !h.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            "rationale" if rationale.is_empty() => rationale = value.to_owned(),
            "preset" if preset.is_none() => preset = Some(value.to_owned()),
            "budget" if budget.is_none() => budget = Some(value.parse().ok()?),
            _ => return None,
        }
    }
    let topic = topic.filter(|t| valid_topic(t))?;
    if handles.is_empty() && preset.is_none() {
        return None;
    }
    Some(Proposal {
        topic,
        handles,
        rationale,
        preset,
        budget,
    })
}

/// `[a-z0-9_-]{1,64}`, the profile name rule.
pub fn valid_topic(t: &str) -> bool {
    (1..=MAX_TOPIC_CHARS).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Resolve a proposal against the configured presets and the anti-nag state.
/// `open` is true when a suggestion is already open in the conversation;
/// `dismissed` lists its dismissed topics.
pub fn resolve(
    p: Option<Proposal>,
    presets: &std::collections::BTreeMap<String, EscalationPreset>,
    open: bool,
    dismissed: &[String],
) -> Result<Suggestion, Refused> {
    let p = p.ok_or(Refused::None)?;
    if let Some(name) = &p.preset {
        let preset = presets.get(name).ok_or(Refused::UnknownPreset)?;
        let _ = preset.clean_handles();
    }
    if open {
        return Err(Refused::AlreadyOpen);
    }
    if dismissed.contains(&p.topic) {
        return Err(Refused::Dismissed);
    }
    Ok(match p.preset.as_deref().and_then(|n| presets.get(n)) {
        Some(preset) => Suggestion {
            handles: preset
                .clean_handles()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            budget: Some(preset.budget),
            preset: p.preset,
            topic: p.topic,
            rationale: p.rationale,
        },
        None => Suggestion {
            handles: p.handles,
            rationale: p.rationale,
            budget: p.budget,
            preset: None,
            topic: p.topic,
        },
    })
}

/// The prompt text: handles, rationale, preset and budget, before acceptance.
pub fn render(s: &Suggestion) -> String {
    let mut text = format!(
        "Escalation suggested: {}\nWhy: {}\n",
        one_line(&s.handles.join(", "), 200),
        one_line(&s.rationale, MAX_RATIONALE_CHARS)
    );
    text.push_str(&format!(
        "Preset: {}  Budget estimate: {}\n",
        one_line(s.preset.as_deref().unwrap_or("none"), MAX_TOPIC_CHARS),
        s.budget.map_or("unknown".to_owned(), |b| b.to_string())
    ));
    text.push_str("Nothing opens until you press Accept.");
    text
}

/// What a suggestion button press means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuggestionPress {
    /// Accept the open suggestion.
    Accept,
    /// Dismiss it.
    Dismiss,
    /// Not a live suggestion button.
    Unknown,
}

/// Bounded table mapping short `e<nonce>-<token>:y|n` button data to chats,
/// with the same process nonce rule as the approval table.
#[derive(Debug)]
pub struct SuggestionButtons {
    entries: VecDeque<(u64, ChatId)>,
    next_token: u64,
    nonce: u64,
}

impl Default for SuggestionButtons {
    fn default() -> Self {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        Self {
            entries: VecDeque::new(),
            next_token: 0,
            nonce,
        }
    }
}

impl SuggestionButtons {
    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// The Accept / Dismiss prompt for a suggestion, remembered for `chat`.
    pub fn prompt_for(&mut self, chat: ChatId, s: &Suggestion) -> ApprovalPrompt {
        self.entries.retain(|(_, c)| *c != chat);
        while self.entries.len() >= MAX_LIVE {
            self.entries.pop_front();
        }
        self.next_token += 1;
        self.entries.push_back((self.next_token, chat));
        ApprovalPrompt {
            text: render(s),
            buttons: vec![vec![
                Button {
                    label: "Accept".into(),
                    data: format!("e{:x}-{}:y", self.nonce, self.next_token),
                },
                Button {
                    label: "Dismiss".into(),
                    data: format!("e{:x}-{}:n", self.nonce, self.next_token),
                },
            ]],
        }
    }

    /// Resolve a press from `chat`. A live press consumes its entry.
    pub fn resolve(&mut self, chat: ChatId, data: &str) -> SuggestionPress {
        let Some(rest) = data.strip_prefix('e') else {
            return SuggestionPress::Unknown;
        };
        let Some((body, tail)) = rest.split_once(':') else {
            return SuggestionPress::Unknown;
        };
        let Some((nonce, num)) = body.split_once('-') else {
            return SuggestionPress::Unknown;
        };
        if !nonce.bytes().all(|b| b.is_ascii_hexdigit()) || nonce.is_empty() {
            return SuggestionPress::Unknown;
        }
        let (Ok(nonce), Ok(token)) = (u64::from_str_radix(nonce, 16), num.parse::<u64>()) else {
            return SuggestionPress::Unknown;
        };
        if nonce != self.nonce {
            return SuggestionPress::Unknown;
        }
        let Some(pos) = self.entries.iter().position(|(t, _)| *t == token) else {
            return SuggestionPress::Unknown;
        };
        if self.entries[pos].1 != chat {
            return SuggestionPress::Unknown;
        }
        self.entries.remove(pos);
        match tail {
            "y" => SuggestionPress::Accept,
            "n" => SuggestionPress::Dismiss,
            _ => SuggestionPress::Unknown,
        }
    }
}

/// Collapse whitespace, drop control characters, truncate to `max` characters
/// with an ellipsis when cut.
fn one_line(s: &str, max: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(max - 1).collect();
    out.push('\u{2026}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn presets() -> BTreeMap<String, EscalationPreset> {
        toml::from_str("[reviewer]\nhandles = [\"@review\", \"@sec\"]\nbudget = 5000\n").unwrap()
    }

    #[test]
    fn a_proposal_is_the_last_line_and_is_stripped() {
        let (shown, p) = split_reply("Answer.\n\nescalate: topic=review; handles=@a\n\n");
        assert_eq!(shown, "Answer.");
        assert_eq!(p.unwrap().topic, "review");
        assert_eq!(split_reply("plain").1, None);
        assert_eq!(split_reply("escalate: mid\n").1, None);
    }

    #[test]
    fn proposals_parse_and_reject_garbage() {
        let p = parse_proposal(
            "topic=review; handles=@a, @b; rationale=needs a second pair of eyes; \
             preset=reviewer; budget=12",
        )
        .unwrap();
        assert_eq!(p.handles, vec!["@a", "@b"]);
        assert_eq!(p.preset.as_deref(), Some("reviewer"));
        assert_eq!(p.budget, Some(12));
        for bad in [
            "handles=@a",
            "topic=Bad; handles=@a",
            "topic=t",
            "topic=t; budget=x",
            "topic=t; handles=@a; junk=1",
        ] {
            assert_eq!(parse_proposal(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_preset_supplies_handles_and_budget_and_unknown_is_refused() {
        let p = parse_proposal("topic=review; preset=reviewer; budget=1").unwrap();
        let s = resolve(Some(p), &presets(), false, &[]).unwrap();
        assert_eq!(s.handles, vec!["@review", "@sec"]);
        assert_eq!(s.budget, Some(5000));
        let p = parse_proposal("topic=review; preset=invented; handles=@x").unwrap();
        assert_eq!(
            resolve(Some(p), &presets(), false, &[]),
            Err(Refused::UnknownPreset)
        );
        let p = parse_proposal("topic=review; handles=@a; budget=7").unwrap();
        let s = resolve(Some(p), &presets(), false, &[]).unwrap();
        assert_eq!(
            (s.handles, s.budget, s.preset),
            (vec!["@a".to_string()], Some(7), None::<String>)
        );
    }

    #[test]
    fn anti_nag_open_and_dismissed_block() {
        let p = || parse_proposal("topic=review; handles=@a").unwrap();
        assert_eq!(
            resolve(Some(p()), &presets(), true, &[]),
            Err(Refused::AlreadyOpen)
        );
        assert_eq!(
            resolve(Some(p()), &presets(), false, &["review".into()]),
            Err(Refused::Dismissed)
        );
        assert!(resolve(Some(p()), &presets(), false, &["other".into()]).is_ok());
        assert_eq!(resolve(None, &presets(), false, &[]), Err(Refused::None));
    }

    #[test]
    fn the_prompt_shows_everything_before_acceptance() {
        let p = parse_proposal("topic=review; preset=reviewer; rationale=deep dive").unwrap();
        let s = resolve(Some(p), &presets(), false, &[]).unwrap();
        let mut t = SuggestionButtons::new();
        let prompt = t.prompt_for(ChatId(7), &s);
        for needle in ["@review", "@sec", "deep dive", "reviewer", "5000"] {
            assert!(prompt.text.contains(needle), "{}", prompt.text);
        }
        assert!(prompt.text.contains("Accept"));
        assert_eq!(prompt.buttons[0][0].label, "Accept");
        assert_eq!(prompt.buttons[0][1].label, "Dismiss");
        let (y, n) = (
            prompt.buttons[0][0].data.clone(),
            prompt.buttons[0][1].data.clone(),
        );
        assert!(y.starts_with('e') && y.len() <= 64 && n.len() <= 64);
        assert_eq!(t.resolve(ChatId(8), &y), SuggestionPress::Unknown);
        assert_eq!(t.resolve(ChatId(7), &y), SuggestionPress::Accept);
        assert_eq!(t.resolve(ChatId(7), &n), SuggestionPress::Unknown);
        let prompt = t.prompt_for(ChatId(7), &s);
        assert_eq!(
            t.resolve(ChatId(7), &prompt.buttons[0][1].data),
            SuggestionPress::Dismiss
        );
        for bad in ["", "e1:y", "e1-1:x", "a1-1:y", "e-1:y", "ezz-1:y"] {
            assert_eq!(t.resolve(ChatId(7), bad), SuggestionPress::Unknown);
        }
    }
}
