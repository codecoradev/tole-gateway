//! Mention routing, slice A (issue #41, tole #969 part 1): a leading
//! `@handle` routes a chat message to a persona session.
//!
//! - [`parse`]: the first word of a message, when it starts with `@` and is a
//!   plain handle (`[a-z0-9_-]`, Telegram style: case-insensitive, so it is
//!   folded to lower case). Anything else is not a mention.
//! - [`resolve`]: the pure resolution, in the order tole #969 fixes: an
//!   explicit `[gateway.mentions]` entry, then identity (the handle itself is
//!   the profile name), then the configured fallback profile plus a notice
//!   line. Identity is only tried when the handle passes the profile name
//!   rule; otherwise an unknown handle can never open a session under an
//!   invented name.
//!
//! The app does the IO: a session opened under an identity profile that tole
//! rejects is reported in the chat and falls back with the notice.

use std::collections::BTreeMap;

/// A parsed leading mention: the handle without its `@`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    /// The handle, lower case, without `@`.
    pub handle: String,
    /// The message with the leading `@handle` removed.
    pub rest: String,
}

/// The first word of `text` as a mention, when it is one. A lone `@`, a
/// handle with characters outside `[A-Za-z0-9_-]` or a handle longer than 64
/// bytes is not a mention; a message that does not start with `@` is not one
/// either. Trailing punctuation is stripped first: a person writes
/// `ask @reviewer: why`.
fn clean_token(w: &str) -> &str {
    w.trim_end_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

pub fn parse(text: &str) -> Option<Mention> {
    let t = text.trim_start();
    let (first, rest) = t.split_once(char::is_whitespace).unwrap_or((t, ""));
    let first = clean_token(first);
    let handle = first.strip_prefix('@')?;
    if handle.is_empty() || handle.len() > 64 || !valid_handle(handle) {
        return None;
    }
    Some(Mention {
        handle: handle.to_ascii_lowercase(),
        rest: rest.trim_start().to_owned(),
    })
}

fn valid_handle(h: &str) -> bool {
    h.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Every `@handle` token of `text` in order of appearance (issue #45). A
/// token counts only when it would count as a leading mention: it starts with
/// `@`, is name-rule-valid and at most 64 bytes; anything else (a mid-word
/// `a@b.com`, a lone `@`) is skipped. Repeated handles are kept once, at
/// their first position. Empty when the message mentions nobody.
pub fn parse_all(text: &str) -> Vec<Mention> {
    let mut out: Vec<Mention> = Vec::new();
    for word in text.split_whitespace() {
        let Some(m) = parse(word) else {
            continue;
        };
        if !out.iter().any(|s: &Mention| s.handle == m.handle) {
            out.push(m);
        }
    }
    out
}

/// The message with every mention-looking token removed, whitespace
/// collapsed. A token is mention-looking when it starts with `@` and names
/// something after it — valid or not, garbage handles do not reach the
/// question either.
pub fn strip_handles(text: &str) -> String {
    text.split_whitespace()
        .filter(|w| !(w.starts_with('@') && w.len() > 1))
        .collect::<Vec<_>>()
        .join(" ")
}

/// How a mention was resolved. Pure data: the app logs and speaks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// `[gateway.mentions]` names the profile for this handle.
    Explicit {
        /// The profile the entry names.
        profile: String,
    },
    /// No entry: the handle itself is used as the profile name.
    Identity {
        /// Same as the handle.
        profile: String,
    },
    /// The handle cannot name a profile (it breaks the name rule): the
    /// fallback profile is used and the reply carries a notice.
    Fallback {
        /// The fallback profile, when one is configured.
        profile: Option<String>,
        /// The notice line the reply starts with.
        notice: String,
    },
}

/// The notice line shown when a handle fell back to the default profile.
pub fn fallback_notice(handle: &str, profile: Option<&str>) -> String {
    format!(
        "I don't know @{handle}, so this went to the default profile ({}).",
        profile.unwrap_or("tole-default")
    )
}

/// Resolve a handle, in the order tole #969 fixes: explicit `[gateway.mentions]`
/// entry > identity (the handle as the profile name) > the fallback profile
/// with a notice. `fallback` is the profile a plain (unmentioned) message of
/// the chat opens under.
pub fn resolve(
    handle: &str,
    mentions: &BTreeMap<String, String>,
    fallback: Option<&str>,
) -> Resolved {
    if let Some(profile) = mentions.get(handle) {
        return Resolved::Explicit {
            profile: profile.clone(),
        };
    }
    if valid_handle(handle) {
        return Resolved::Identity {
            profile: handle.to_owned(),
        };
    }
    Resolved::Fallback {
        profile: fallback.map(str::to_owned),
        notice: fallback_notice(handle, fallback),
    }
}

impl Resolved {
    /// The profile the persona session opens under (`None`: tole's default).
    pub fn profile(&self) -> Option<&str> {
        match self {
            Resolved::Explicit { profile } | Resolved::Identity { profile } => Some(profile),
            Resolved::Fallback { profile, .. } => profile.as_deref(),
        }
    }

    /// The notice the reply must start with, when it must.
    pub fn notice(&self) -> Option<&str> {
        match self {
            Resolved::Fallback { notice, .. } => Some(notice),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(h, p)| ((*h).to_owned(), (*p).to_owned()))
            .collect()
    }

    #[test]
    fn the_first_word_is_the_mention_and_the_rest_follows() {
        let m = parse("@market-research who are our rivals?").unwrap();
        assert_eq!(m.handle, "market-research");
        assert_eq!(m.rest, "who are our rivals?");
        let m = parse("  @Review_2 do it\nnow").unwrap();
        assert_eq!(m.handle, "review_2");
        assert_eq!(m.rest, "do it\nnow");
        assert_eq!(parse("@solo").map(|m| m.rest), Some(String::new()));
    }

    #[test]
    fn parse_all_keeps_every_valid_handle_once_in_order() {
        assert!(parse_all("hello there a@b.com @").is_empty());
        assert_eq!(
            parse_all("@solo that is all"),
            vec![Mention {
                handle: "solo".into(),
                rest: String::new()
            }]
        );
        let two = parse_all("@alpha ask @Beta-2 why");
        assert_eq!(
            two.iter().map(|m| m.handle.as_str()).collect::<Vec<_>>(),
            ["alpha", "beta-2"]
        );
        let three = parse_all("@a x @b y @c");
        assert_eq!(three.len(), 3);
        // Invalid tokens are skipped, repeats keep their first position.
        // "@Bad!" parses as the handle "bad" — trailing punctuation is
        // stripped (a person writes "@reviewer:" just the same).
        let mixed = parse_all("@Bad! @ok mail me@x.com @ok @Ünïcode @second");
        assert_eq!(
            mixed.iter().map(|m| m.handle.as_str()).collect::<Vec<_>>(),
            ["bad", "ok", "second"]
        );
        assert_eq!(strip_handles("@a x @Bad! @b y"), "x y");
    }

    #[test]
    fn anything_else_is_not_a_mention() {
        for t in [
            "hello @x",
            "email me at a@b.com",
            "@",
            "@ bad",
            // Mid-token punctuation is not stripped — only trailing.
            "@re:view",
            "@Ünïcode",
            "@way_too_long_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(parse(t).is_none(), "{t:?}");
        }
    }

    #[test]
    fn explicit_beats_identity_beats_fallback() {
        let t = table(&[("market-research", "market-research"), ("bob", "robert")]);
        assert_eq!(
            resolve("market-research", &t, Some("default")),
            Resolved::Explicit {
                profile: "market-research".into()
            }
        );
        // A remapped handle opens under the mapped profile, not its own name.
        assert_eq!(
            resolve("bob", &t, Some("default")),
            Resolved::Explicit {
                profile: "robert".into()
            }
        );
        // Not configured: the handle is the profile name.
        assert_eq!(
            resolve("security-audit", &t, Some("default")),
            Resolved::Identity {
                profile: "security-audit".into()
            }
        );
        assert_eq!(
            resolve("security-audit", &t, Some("default")).profile(),
            Some("security-audit")
        );
        assert_eq!(
            resolve("security-audit", &t, Some("default")).notice(),
            None
        );
        // Identity with no fallback configured still names the handle.
        assert!(matches!(
            resolve("x", &BTreeMap::new(), None),
            Resolved::Identity { .. }
        ));
    }

    #[test]
    fn a_handle_that_cannot_be_a_profile_falls_back_with_a_notice() {
        let t = table(&[]);
        let r = resolve("Bad Name", &t, Some("default"));
        assert_eq!(
            r,
            Resolved::Fallback {
                profile: Some("default".into()),
                notice: fallback_notice("Bad Name", Some("default"))
            }
        );
        assert_eq!(
            r.notice().unwrap(),
            "I don't know @Bad Name, so this went to the default profile (default)."
        );
        let r = resolve("Bad Name", &t, None);
        assert_eq!(r.profile(), None);
        assert!(r.notice().unwrap().contains("tole-default"));
    }
}

#[cfg(test)]
mod trailing_punct_tests {
    use super::*;

    #[test]
    fn trailing_punctuation_does_not_break_a_mention() {
        let m = parse("@reviewer: apakah arsitektur sudah layak rilis?")
            .expect("a colon after the handle is punctuation, not the name");
        assert_eq!(m.handle, "reviewer");
        assert!(m.rest.starts_with("apakah"));

        let all = parse_all("@default tanya @reviewer: kenapa?");
        assert_eq!(
            all.iter().map(|m| m.handle.as_str()).collect::<Vec<_>>(),
            ["default", "reviewer"],
            "the fold must see both personas even with trailing punctuation"
        );

        // Mid-token punctuation is still not a handle.
        assert!(parse("@re:view").is_none());
        // Emails stay non-mentions.
        assert!(parse("mail@x.com").is_none());
    }
}
