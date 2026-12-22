//! Message splitting for Discord.
//!
//! Rendering choice: plain text, no markdown. Tool output, file paths and
//! diffs are full of `_ * [ ] ( ) ~ ` > # + - = | { }`; every one of them is
//! special in Discord markdown, and one missed escape mangles the message or
//! triggers an unwanted mention. Plain text cannot fail that way.
//!
//! The splitter mirrors the Telegram one; only the limit differs (2000).

/// Discord's per-message limit.
const MAX_LEN: usize = 2000;

/// Most parts one message may be split into. Longer text is cut and ends
/// with a notice naming how much was left out.
const MAX_PARTS: usize = 20;

/// Length in UTF-16 code units. Discord counts text after parsing, and
/// UTF-16 units are never smaller than characters, so staying under the
/// limit in units is safe under either reading of "2000 characters".
#[cfg(test)]
fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// End (byte offset) of the next part of `rest`: at most [`MAX_LEN`] UTF-16
/// units, preferring a line break, then a space, then a hard cut. Only the
/// window of at most `MAX_LEN + 1` units is scanned, never the whole rest.
fn next_cut(rest: &str) -> usize {
    let mut units = 0;
    let mut hard_end = None;
    for (i, c) in rest.char_indices() {
        units += c.len_utf16();
        if units > MAX_LEN {
            hard_end = Some(i);
            break;
        }
    }
    let Some(hard_end) = hard_end else {
        return rest.len();
    };
    let window = &rest[..hard_end];
    window
        .rfind('\n')
        .map(|i| i + 1)
        .or_else(|| {
            window
                .rfind(char::is_whitespace)
                .map(|i| i + window[i..].chars().next().map_or(1, char::len_utf8))
        })
        .filter(|&c| c > 0)
        .unwrap_or(hard_end)
}

/// Split `text` into parts of at most [`MAX_LEN`] UTF-16 units, preferring a
/// line break, then a space, then a hard cut on a character boundary.
/// Whitespace-only parts are dropped, so blank input gives no parts; the
/// parts of non-blank input concatenate back to the input (up to dropped
/// blanks). At most [`MAX_PARTS`] parts come back: when the text needs more,
/// the first `MAX_PARTS - 1` are kept and the last part is a short notice
/// with the number of characters left out. Cost is linear in the length.
pub(crate) fn split_message(text: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    // Start of the text that went into the last part, to count what a cut drops.
    let mut last_start = 0;
    let mut pos = 0;
    while pos < text.len() {
        let rest = &text[pos..];
        let cut = next_cut(rest);
        if !rest[..cut].trim().is_empty() {
            if parts.len() == MAX_PARTS {
                // One part too many: drop the last kept part, say so instead.
                parts.pop();
                let dropped = text[last_start..].chars().count();
                parts.push(format!("[output truncated: {dropped} more characters]"));
                return parts;
            }
            last_start = pos;
            parts.push(rest[..cut].to_string());
        }
        pos += cut;
    }
    parts
}

/// Cut one message to [`MAX_LEN`] UTF-16 units at a character boundary,
/// ending with an ellipsis; under the limit the text comes back unchanged.
/// Used for single-message edits (approval prompts), never for splitting.
pub(crate) fn truncate_one(text: &str) -> String {
    if text.chars().map(char::len_utf16).sum::<usize>() <= MAX_LEN {
        return text.to_string();
    }
    let mut units = 0;
    let mut end = 0;
    for (i, c) in text.char_indices() {
        units += c.len_utf16();
        if units > MAX_LEN - 1 {
            break;
        }
        end = i + c.len_utf8();
    }
    format!("{}\u{2026}", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_one_keeps_short_text_and_marks_a_cut() {
        assert_eq!(truncate_one("hello"), "hello");
        let cut = truncate_one(&"é".repeat(MAX_LEN + 5));
        assert!(utf16_len(&cut) <= MAX_LEN);
        assert!(cut.ends_with('\u{2026}'));
    }

    #[test]
    fn short_text_stays_one_part() {
        assert_eq!(split_message("hello"), vec!["hello".to_string()]);
        assert!(split_message("   \n ").is_empty());
    }

    #[test]
    fn splits_at_the_limit_preferring_line_breaks() {
        let line = "x".repeat(MAX_LEN - 2);
        let text = format!("{line}\nsecond line");
        let parts = split_message(&text);
        assert_eq!(parts.len(), 2);
        // Parts concatenate back to the input (up to dropped blanks), so the
        // first part carries its line break.
        assert_eq!(parts[0].trim(), line);
        assert_eq!(parts[1], "second line");
    }

    #[test]
    fn a_hard_cut_never_splits_a_char() {
        let text = "é".repeat(MAX_LEN + 5);
        let parts = split_message(&text);
        assert!(parts.len() >= 2);
        // Every part reassembles (up to dropped blanks).
        let joined: String = parts.concat();
        assert!(joined.contains("more characters") || joined == text);
    }

    #[test]
    fn very_long_text_is_capped_with_a_notice() {
        let text = "word ".repeat(MAX_LEN * MAX_PARTS);
        let parts = split_message(&text);
        assert_eq!(parts.len(), MAX_PARTS);
        assert!(parts.last().unwrap().contains("more characters"));
    }

    #[test]
    fn parts_respect_the_limit() {
        let text = "word ".repeat(1000);
        for part in split_message(&text) {
            assert!(utf16_len(&part) <= MAX_LEN);
        }
    }
}
