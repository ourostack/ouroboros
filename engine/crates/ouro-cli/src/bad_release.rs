//! A release somebody marked bad on GitHub, so no machine installs it and the ones on it go back.
//!
//! The mark is the first line of the release's own notes, which `engine/tools/mark-release` writes:
//! `> **Bad release.** Works on v2-2.0.6. Case: a message sent during a restart is lost`. It names
//! an earlier release where the same case works, since going back doesn't help otherwise. Taking
//! the line out takes the mark off. [`crate::updater::run_update`] reads it with the release list.

use crate::updater;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const STARTS: &str = "> **Bad release.**";
/// In every build that reads marks. One from before would install the marked release again.
static READS: &[u8] = b"\x1eouro-v2-reads-bad-release-marks\x1e";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BadRelease {
    pub tag: String,
    /// The release before it, where the case works.
    pub works_on: String,
    /// What goes wrong, in one line.
    pub case: String,
}

impl std::fmt::Display for BadRelease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is marked bad on GitHub ({}; it works on {})",
            self.tag, self.case, self.works_on
        )
    }
}

/// The mark on release `tag`, or why there is one that can't be read.
pub(crate) fn read(tag: &str, notes: &Value) -> Result<Option<BadRelease>, String> {
    let first = notes.as_str().unwrap_or_default().trim_start().lines();
    let first = first.take(1).collect::<String>();
    if !first.to_lowercase().contains("**bad release") {
        return Ok(None);
    }
    let parts = first
        .strip_prefix(STARTS)
        .and_then(|rest| rest.trim().strip_prefix("Works on "))
        .and_then(|rest| rest.split_once(". Case: "))
        .map(|(works_on, case)| (works_on.trim(), case.trim()))
        .filter(|(works_on, case)| updater::is_newer(works_on, tag) && !case.is_empty());
    let (works_on, case) = parts.ok_or_else(|| {
        format!(
            "the bad-release mark on {tag} can't be read, so nothing was changed: its notes should start with `{STARTS} Works on <earlier tag>. Case: <what goes wrong>`"
        )
    })?;
    Ok(Some(BadRelease {
        tag: tag.to_owned(),
        works_on: works_on.to_owned(),
        case: case.to_owned(),
    }))
}

/// What a build that reads marks has in it.
pub(crate) fn marker() -> &'static [u8] {
    // Without the black box the compiler may leave the marker out of the binary.
    std::hint::black_box(READS)
}

/// What an update did about the marked releases it met, as the end of a sentence.
pub(crate) fn say(marked: &[BadRelease], from: &str, to: &str) -> String {
    marked
        .iter()
        .map(|bad| {
            let next = if bad.tag == to || bad.tag == from {
                String::new()
            } else {
                format!(
                    ", so it was skipped; `{} update --version {}` installs it anyway",
                    crate::TOOL_NAME,
                    bad.tag
                )
            };
            format!(". {bad}{next}")
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    const TAG: &str = "v2-2.0.7";

    #[test]
    fn a_mark_is_the_first_line_and_names_the_case_and_where_it_works() {
        let notes = "> **Bad release.** Works on v2-2.0.6. Case: a sent message is lost. Twice.\r\n\r\n## What's Changed";
        let bad = read(TAG, &json!(notes)).unwrap().unwrap();
        assert_eq!((&*bad.tag, &*bad.works_on), (TAG, "v2-2.0.6"));
        assert_eq!(bad.case, "a sent message is lost. Twice.");
        // Notes that only talk about marks are no mark.
        for notes in [
            json!("## What's Changed\n> **Bad release.** Works on v2-2.0.6. Case: x"),
            json!("Bad releases are skipped"),
            json!(""),
            json!(null),
        ] {
            assert_eq!(read(TAG, &notes), Ok(None), "{notes}");
        }
    }

    #[test]
    fn a_mark_without_a_case_or_an_earlier_release_says_what_it_should_be() {
        for notes in [
            "> **Bad release.**",
            "> **Bad release.** Works on v2-2.0.6. Case: ",
            "> **Bad release.** Works on v2-2.0.7. Case: x",
            "> **Bad release.** Works on nothing. Case: x",
            "**bad release** it loses messages",
        ] {
            let why = read(TAG, &json!(notes)).unwrap_err();
            assert!(why.contains("Works on <earlier tag>"), "{notes}: {why}");
        }
    }
}
