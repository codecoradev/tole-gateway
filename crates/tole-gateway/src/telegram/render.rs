//! Telegram rendering: the platform limits around the shared splitter.
//!
//! Rendering choice: plain text, no markdown. Tool output, file paths and
//! diffs are full of `_ * [ ] ( ) ~ ` > # + - = | { }`; every one of them is
//! special in MarkdownV2, and one missed escape makes the platform
//! reject or mangle the message. Plain text cannot fail that way.
//!
//! The splitter and the single-message truncation live in [`crate::render`];
//! this module only pins the limits.

use crate::render;

/// Telegram's per-message limit, in UTF-16 code units.
pub(crate) const MAX_LEN: usize = 4096;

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

    fn check(text: &str) -> Vec<String> {
        let parts = split(text);
        for p in &parts {
            assert!(utf16_len(p) <= MAX_LEN, "part too long: {}", utf16_len(p));
            assert!(!p.is_empty());
        }
        assert_eq!(parts.concat(), text);
        parts
    }

    #[test]
    fn short_and_blank() {
        assert_eq!(check("hello"), vec!["hello"]);
        assert!(split("").is_empty());
        assert!(split("  \n ").is_empty());
    }

    #[test]
    fn exact_limit_is_one_part() {
        assert_eq!(check(&"a".repeat(MAX_LEN)).len(), 1);
        assert_eq!(check(&"a".repeat(MAX_LEN + 1)).len(), 2);
    }

    #[test]
    fn splits_at_line_boundaries() {
        let line = "x".repeat(99);
        let text = (0..100)
            .map(|_| line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let parts = check(&text);
        assert!(parts.len() >= 3);
        for p in &parts[..parts.len() - 1] {
            assert!(p.ends_with('\n'));
        }
    }

    #[test]
    fn splits_at_word_boundaries() {
        let text = "word ".repeat(2000);
        let parts = check(&text);
        assert!(parts.len() >= 3);
        for p in &parts[..parts.len() - 1] {
            assert!(p.ends_with(' '));
        }
    }

    #[test]
    fn single_very_long_line_is_hard_cut() {
        let text = "z".repeat(10_000);
        let parts = check(&text);
        assert_eq!(parts.len(), 3);
    }

    #[test]
    fn parts_are_capped_with_a_notice() {
        // 25 full parts of hard-cut text.
        let text = "z".repeat(MAX_LEN * 25);
        let parts = split(&text);
        assert_eq!(parts.len(), MAX_PARTS);
        let kept = MAX_PARTS - 1;
        for p in &parts[..kept] {
            assert_eq!(p.len(), MAX_LEN);
        }
        let left = MAX_LEN * 25 - MAX_LEN * kept;
        assert_eq!(
            parts[kept],
            format!("[output truncated: {left} more characters]")
        );
        // Exactly MAX_PARTS parts is not truncated.
        let exact = "z".repeat(MAX_LEN * MAX_PARTS);
        let parts = split(&exact);
        assert_eq!(parts.len(), MAX_PARTS);
        assert!(parts.iter().all(|p| p.len() == MAX_LEN));
    }

    #[test]
    fn huge_text_splits_in_linear_time() {
        let text = "ab cd\n".repeat(2_000_000);
        let t = std::time::Instant::now();
        let parts = split(&text);
        assert_eq!(parts.len(), MAX_PARTS);
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn truncate_one_fits_or_ends_with_ellipsis() {
        assert_eq!(truncate("hello"), "hello");
        assert_eq!(truncate(""), "");
        let exact = "a".repeat(MAX_LEN);
        assert_eq!(truncate(&exact), exact);
        let long = "😀".repeat(5000);
        let t = truncate(&long);
        assert!(utf16_len(&t) <= MAX_LEN);
        assert!(t.ends_with('\u{2026}'));
        let t = truncate(&"a".repeat(MAX_LEN + 1));
        assert_eq!(utf16_len(&t), MAX_LEN);
    }

    #[test]
    fn multibyte_never_cut_inside_a_char() {
        // 3-byte chars and 4-byte (surrogate pair) chars.
        let cjk = "漢".repeat(5000);
        check(&cjk);
        let emoji = "😀".repeat(5000);
        let parts = check(&emoji);
        for p in &parts {
            assert!(utf16_len(p) <= MAX_LEN);
        }
        let mixed = "aé漢😀".repeat(3000);
        check(&mixed);
    }
}
