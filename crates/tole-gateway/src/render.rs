//! Message splitting, shared by every adapter and parameterized by the
//! platform limit.
//!
//! Rendering choice: plain text, no `parse_mode`, no markdown. Tool output,
//! file paths and diffs are full of `_ * [ ] ( ) ~ ` > # + - = | { }`; every
//! one of them is special in Telegram's MarkdownV2 and in Discord markdown,
//! and one missed escape makes the platform reject or mangle the whole
//! message. Plain text cannot fail that way.
//!
//! Lengths are counted in UTF-16 code units. Both platforms count text after
//! parsing, and UTF-16 units are never smaller than characters, so staying
//! under the limit in units is safe under either reading of "N characters".

/// End (byte offset) of the next part of `rest`: at most `max_len` UTF-16
/// units, preferring a line break, then a space, then a hard cut. Only the
/// window of at most `max_len + 1` units is scanned, never the whole rest.
fn next_cut(rest: &str, max_len: usize) -> usize {
    let mut units = 0;
    let mut hard_end = None;
    for (i, c) in rest.char_indices() {
        units += c.len_utf16();
        if units > max_len {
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

/// Split `text` into parts of at most `max_len` UTF-16 units, preferring a
/// line break, then a space, then a hard cut on a character boundary.
/// Whitespace-only parts are dropped, so blank input gives no parts; the parts
/// of non-blank input concatenate back to the input (up to dropped blanks).
/// At most `max_parts` parts come back: when the text needs more, the first
/// `max_parts - 1` are kept and the last part is a short notice with the
/// number of characters left out. Cost is linear in the text length.
pub(crate) fn split_message(text: &str, max_len: usize, max_parts: usize) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    // Start of the text that went into the last part, to count what a cut drops.
    let mut last_start = 0;
    let mut pos = 0;
    while pos < text.len() {
        let rest = &text[pos..];
        let cut = next_cut(rest, max_len);
        if !rest[..cut].trim().is_empty() {
            if parts.len() == max_parts {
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

/// `text` as one message: unchanged when it fits, otherwise cut at a char
/// boundary and ended with an ellipsis, so the result is at most `max_len`
/// UTF-16 units. Used for single-message edits (approval prompts), never for
/// splitting.
pub(crate) fn truncate_one(text: &str, max_len: usize) -> String {
    if text.encode_utf16().take(max_len + 1).count() <= max_len {
        return text.to_string();
    }
    // Over the limit: keep room for the one-unit ellipsis.
    let mut units = 0;
    let mut end = 0;
    for (i, c) in text.char_indices() {
        units += c.len_utf16();
        if units > max_len - 1 {
            break;
        }
        end = i + c.len_utf8();
    }
    format!("{}\u{2026}", &text[..end])
}
