//! Shared grapheme/word-boundary arithmetic for the single-line field
//! and the multi-line area. Both editors operate on UTF-8 byte offsets
//! that must stay on grapheme-cluster boundaries; movement and word
//! skipping used to be implemented twice (once per widget) with drift
//! risk, so the pure text functions live here and both delegate.

use unicode_segmentation::UnicodeSegmentation;

/// Whether `ch` counts as a word character for word movement.
pub(crate) fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Clamp an offset into bounds and snap it down to a char boundary.
pub(crate) fn clamp_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// Previous grapheme boundary strictly below `offset` (0 at start).
pub(crate) fn previous_boundary(text: &str, offset: usize) -> usize {
    text.grapheme_indices(true)
        .rev()
        .find_map(|(idx, _)| (idx < offset).then_some(idx))
        .unwrap_or(0)
}

/// Next grapheme boundary strictly above `offset` (`len` at end).
pub(crate) fn next_boundary(text: &str, offset: usize) -> usize {
    text.grapheme_indices(true)
        .find(|(idx, _)| *idx > offset)
        .map(|(idx, _)| idx)
        .unwrap_or_else(|| text.len())
}

/// Grapheme starts plus a trailing `len` sentinel.
pub(crate) fn grapheme_starts(text: &str) -> Vec<usize> {
    let mut starts: Vec<usize> = text.grapheme_indices(true).map(|(i, _)| i).collect();
    starts.push(text.len());
    starts
}

/// First char of each grapheme cluster, in order.
fn grapheme_first_chars(text: &str) -> Vec<char> {
    text.graphemes(true)
        .filter_map(|g| g.chars().next())
        .collect()
}

/// Start of the previous word: skip separators backwards, then skip
/// word graphemes backwards.
pub(crate) fn previous_word_boundary(text: &str, offset: usize) -> usize {
    let starts = grapheme_starts(text);
    let chars = grapheme_first_chars(text);
    let mut pos = starts.iter().filter(|&&s| s < offset).count();
    while pos > 0 {
        match chars.get(pos - 1) {
            Some(ch) if is_word_char(*ch) => break,
            Some(_) => pos -= 1,
            None => break,
        }
    }
    while pos > 0 {
        match chars.get(pos - 1) {
            Some(ch) if is_word_char(*ch) => pos -= 1,
            _ => break,
        }
    }
    starts.get(pos).copied().unwrap_or(0)
}

/// End of the next word: skip separators, then word graphemes.
pub(crate) fn next_word_boundary(text: &str, offset: usize) -> usize {
    let starts = grapheme_starts(text);
    let chars = grapheme_first_chars(text);
    let total = chars.len();
    let mut pos = starts.iter().filter(|&&s| s < offset).count().min(total);
    while pos < total {
        match chars.get(pos) {
            Some(ch) if is_word_char(*ch) => break,
            Some(_) => pos += 1,
            None => break,
        }
    }
    while pos < total {
        match chars.get(pos) {
            Some(ch) if is_word_char(*ch) => pos += 1,
            _ => break,
        }
    }
    starts.get(pos).copied().unwrap_or(text.len())
}
