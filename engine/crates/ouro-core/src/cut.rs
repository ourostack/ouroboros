//! Shortening text so that whoever reads it can tell.

use crate::redact::cut_before_key;

/// What ends a text that was cut short.
pub const MARK: char = '…';

/// `text`, or when it is longer than `chars` characters, its start ended by [`MARK`], `chars` long at
/// most. What a model reads is cut with this: a text that just stops reads as all there was.
/// Redact first, because half a secret can be too short to know. A link's key is never cut.
pub fn cut(text: &str, chars: usize) -> String {
    if text.char_indices().nth(chars).is_none() {
        return text.to_string();
    }
    let start = cut_before_key(text, chars.saturating_sub(1));
    format!("{}{MARK}", start.trim_end())
}

#[cfg(test)]
mod tests {
    use super::cut;

    #[test]
    fn only_a_text_that_was_cut_says_so() {
        assert_eq!(cut("héllo", 5), "héllo");
        assert_eq!(cut("héllo!", 5), "héll…");
        assert_eq!(cut("one two", 5), "one…");
        assert_eq!(cut("one", 0), "…");
    }
}
