//! Finding pieces of a blocked message in other text.

use serde_json::Value;
use std::collections::HashSet;
use std::ops::Range;

/// Every stretch of [`BlockedRuns::CHARS`] characters of some blocked messages, so that a cut or
/// partly quoted copy is found as well as a whole one.
#[derive(Default)]
pub struct BlockedRuns(HashSet<String>);

impl BlockedRuns {
    /// Origin: Slugger's lane for ouroboros#5586, 2026-12-31, on its reviewer's suggestion. About
    /// four words: long enough that other people's text seldom has it by chance. A guess, not
    /// measured; a shorter piece isn't found.
    pub const CHARS: usize = 24;

    pub fn of<'a>(messages: impl IntoIterator<Item = &'a str>) -> Self {
        let mut runs = HashSet::new();
        for words in messages {
            for form in [words, &in_json(words)] {
                let telling = |run: &&str| run.contains(char::is_alphanumeric);
                runs.extend(
                    (windows(form).map(|at| &form[at]))
                        .filter(telling)
                        .map(String::from),
                );
            }
        }
        Self(runs)
    }

    /// Where `text` repeats them, in order. Two of these can overlap.
    pub fn find<'t>(&'t self, text: &'t str) -> impl Iterator<Item = Range<usize>> + 't {
        let any = !self.0.is_empty();
        (any.then(|| windows(text)).into_iter().flatten())
            .filter(|at| self.0.contains(&text[at.clone()]))
    }
}

/// `words` as they read inside a JSON string.
pub(crate) fn in_json(words: &str) -> String {
    let quoted = Value::String(words.into()).to_string();
    quoted[1..quoted.len() - 1].into()
}

fn windows(text: &str) -> impl Iterator<Item = Range<usize>> {
    let ends = (text.char_indices().map(|(at, _)| at)).chain([text.len()]);
    let ends: Vec<usize> = ends.collect();
    (BlockedRuns::CHARS..ends.len()).map(move |end| ends[end - BlockedRuns::CHARS]..ends[end])
}
