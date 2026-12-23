//! Discord rendering: the platform limits around the shared splitter.
//!
//! Rendering choice: plain text, no markdown. Tool output, file paths and
//! diffs are full of `_ * [ ] ( ) ~ ` > # + - = | { }`; every one of them is
//! special in Discord markdown, and one missed escape makes the platform
//! reject or mangle the message. Plain text cannot fail that way.
//!
//! The splitter and the single-message truncation live in [`crate::render`];
//! this module only pins the limits.

use crate::render;

/// Discord's per-message limit, in UTF-16 code units.
pub(crate) const MAX_LEN: usize = 2000;

/// Most parts one message may be split into. Longer text is cut and ends
/// with a notice naming how much was left out.
pub(crate) const MAX_PARTS: usize = 20;

/// Split `text` into parts of at most [`MAX_LEN`] UTF-16 units; the
/// contract is [`render::split_message`]'s.
pub(crate) fn split(text: &str) -> Vec<String> {
    render::split_message(text, MAX_LEN, MAX_PARTS)
}

/// `text` as one message: unchanged when it fits, otherwise cut at a char
/// boundary and ended with an ellipsis; see [`render::truncate_one`].
pub(crate) fn truncate(text: &str) -> String {
    render::truncate_one(text, MAX_LEN)
}

/// Length in UTF-16 code units (test helper).
#[cfg(test)]
fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_one_keeps_short_text_and_marks_a_cut() {
        assert_eq!(truncate("hello"), "hello");
        let cut = truncate(&"é".repeat(MAX_LEN + 5));
        assert!(utf16_len(&cut) <= MAX_LEN);
        assert!(cut.ends_with('\u{2026}'));
    }

    #[test]
    fn short_text_stays_one_part() {
        assert_eq!(split("hello"), vec!["hello".to_string()]);
        assert!(split("   \n ").is_empty());
    }

    #[test]
    fn splits_at_the_limit_preferring_line_breaks() {
        let line = "x".repeat(MAX_LEN - 2);
        let text = format!("{line}\nsecond line");
        let parts = split(&text);
        assert_eq!(parts.len(), 2);
        // Parts concatenate back to the input (up to dropped blanks), so the
        // first part carries its line break.
        assert_eq!(parts[0].trim(), line);
        assert_eq!(parts[1], "second line");
    }

    #[test]
    fn a_hard_cut_never_splits_a_char() {
        let text = "é".repeat(MAX_LEN + 5);
        let parts = split(&text);
        assert!(parts.len() >= 2);
        // Every part reassembles (up to dropped blanks).
        let joined: String = parts.concat();
        assert!(joined.contains("more characters") || joined == text);
    }

    #[test]
    fn very_long_text_is_capped_with_a_notice() {
        let text = "word ".repeat(MAX_LEN * MAX_PARTS);
        let parts = split(&text);
        assert_eq!(parts.len(), MAX_PARTS);
        assert!(parts.last().unwrap().contains("more characters"));
    }

    #[test]
    fn parts_respect_the_limit() {
        let text = "word ".repeat(1000);
        for part in split(&text) {
            assert!(utf16_len(&part) <= MAX_LEN);
        }
    }
}
