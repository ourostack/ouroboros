//! A release somebody marked bad on GitHub, so no machine installs it and the ones on it go back.
//!
//! The mark is the first line of the release's own notes, which `engine/tools/mark-release` writes:
//! `> **Bad release.** Works on v2-2.0.6. Case: a message sent during a restart is lost`. It names
//! an earlier release where the same case works, since going back doesn't help otherwise. Taking
//! the line out takes the mark off. [`crate::updater::run_update`] reads it with the release.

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
        .filter(|(works_on, case)| {
            let order = updater::compare_versions(works_on, tag);
            order == Some(std::cmp::Ordering::Less) && !case.is_empty()
        });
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

/// [`read`] from the page people see the release on. An error when the notes aren't where they
/// should be, since that says nothing about a mark.
pub(crate) fn read_page(
    tag: &str,
    page: &str,
) -> Result<Result<Option<BadRelease>, String>, String> {
    let notes = page
        .split_once("data-test-selector=\"body-content\"")
        .and_then(|(_, rest)| rest.split_once('>'))
        .map(|(_, notes)| notes.trim_start())
        .ok_or_else(|| format!("the page of {tag} doesn't show its notes where it used to"))?;
    let (quote, notes) = match notes.strip_prefix("<blockquote") {
        Some(rest) => ("> ", rest.split_once('>').map_or("", |(_, rest)| rest)),
        None => ("", notes),
    };
    let line = notes.trim_start().lines().next().unwrap_or_default();
    let line = line.split("<br").next().unwrap_or_default();
    let line = line
        .replace("<strong>", "**")
        .replace("</strong>", "**")
        .split('<')
        .enumerate()
        .map(|(i, part)| match i {
            0 => part,
            _ => part.split_once('>').map_or("", |(_, text)| text),
        })
        .collect::<String>()
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    Ok(read(tag, &Value::from(format!("{quote}{line}"))))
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

    /// The notes as GitHub showed them on a release's page and rendered a mark on 2026-12-31.
    #[test]
    fn a_mark_is_read_from_the_release_s_page_too() {
        let page = |notes: &str| {
            format!(
                "<p>Bad release.</p><div data-pjax=\"true\" data-test-selector=\"body-content\" class=\"markdown-body tmp-my-3\">{notes}</div>"
            )
        };
        let marked = "<blockquote>\n<p dir=\"auto\"><strong>Bad release.</strong> Works on v2-2.0.6. Case: a \"sent\" message &amp; its answer are lost in <a class=\"issue-link\" href=\"https://github.com/a/b/issues/1\">#1</a> <code class=\"notranslate\">x</code></p>\n</blockquote>\n<h2 dir=\"auto\">What's Changed</h2>";
        let bad = read_page(TAG, &page(marked)).unwrap().unwrap().unwrap();
        assert_eq!((&*bad.tag, &*bad.works_on), (TAG, "v2-2.0.6"));
        assert_eq!(
            bad.case,
            "a \"sent\" message & its answer are lost in #1 x"
        );
        for notes in [
            "<h2>What's Changed</h2>\n<blockquote>\n<p><strong>Bad release.</strong></p></blockquote>",
            "<p><strong>Full Changelog</strong>: a</p>",
            "",
        ] {
            assert_eq!(read_page(TAG, &page(notes)), Ok(Ok(None)), "{notes}");
        }
        let broken = page("<blockquote>\n<p><strong>Bad release.</strong></p>\n</blockquote>");
        assert!(read_page(TAG, &broken).unwrap().is_err());
        // A page GitHub drew another way is no answer.
        assert!(read_page(TAG, "<p>Bad release.</p>").is_err());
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

    #[test]
    fn an_accepted_mark_with_failed_readback_reports_uncertainty_not_no_change() {
        let script = r###"
import runpy
import sys
from pathlib import Path
from unittest.mock import patch

tool = runpy.run_path(sys.argv[1])
main = tool["main"]
scope = main.__globals__
for tags in [["v2-2.0.7"], ["v2-2.0.7", "v2-2.0.8"]]:
    accepted = []
    saved = {}
    def gh(*args):
        action, tag = args[:2]
        if action == "edit":
            accepted.append(tag)
            saved[tag] = Path(args[args.index("--notes-file") + 1]).read_text()
            return ""
        if tag == tags[-1] and tag in accepted:
            raise SystemExit("nothing was changed: the readback failed")
        return saved.get(tag, "## What's Changed")
    with patch.dict(scope, gh=gh, check=lambda *args: None), patch.object(
        sys, "argv", ["mark-release", *tags, "--works-on", "v2-2.0.6", "--case", "a message is lost"]
    ):
        try:
            main()
        except SystemExit as error:
            says = str(error)
            assert f"GitHub accepted the edit to {tags[-1]}" in says, says
            assert "could not be read back" in says, says
            assert "nothing was changed" not in says, says
            assert "did not" not in says, says
            assert accepted == tags, accepted
        else:
            raise AssertionError("an unverified edit was reported as successful")
"###;
        let python = if cfg!(windows) { "python" } else { "python3" };
        let tool = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("tools")
            .join("mark-release");
        let out = std::process::Command::new(python)
            .args(["-c", script])
            .arg(tool)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// `mark-release` with a stand-in for `gh` that keeps the notes in a file.
    #[cfg(unix)]
    #[test]
    fn what_mark_release_writes_is_read_and_clearing_it_leaves_the_notes_as_they_were() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (gh, notes) = (dir.path().join("gh"), dir.path().join("notes"));
        let script = "#!/bin/sh\n[ \"$1\" = api ] && exec cat \"$(dirname \"$0\")/releases\"\ncase \"$2\" in\n  view) cat \"$(dirname \"$0\")/notes\" ;;\n  edit) while [ \"$1\" != --notes-file ]; do shift; done; cp \"$2\" \"$(dirname \"$0\")/notes\" ;;\nesac\n";
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&notes, "## What's Changed\n* A fix\n").unwrap();
        let list = |six: &str, newer: &[&str]| {
            let one =
                |tag: &str, body: &str| json!({"tag_name": tag, "draft": false, "body": body});
            let mut all = vec![one(TAG, ""), one("v2-2.0.6", six), one("v2-2.0.5", "")];
            all.extend(newer.iter().map(|tag| one(tag, "")));
            let all = json!([all]).to_string();
            std::fs::write(dir.path().join("releases"), all).unwrap();
        };
        let path = std::env::var("PATH").unwrap();
        let mark = |args: &[&str]| {
            let tool = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/mark-release");
            let out = std::process::Command::new("python3")
                .arg(tool)
                .arg(TAG)
                .args(args)
                .env("PATH", format!("{}:{path}", dir.path().display()))
                .output()
                .unwrap();
            let kept = std::fs::read_to_string(&notes).unwrap();
            (out.status.success(), read(TAG, &json!(kept)), kept)
        };
        let case = "a message sent\nduring a restart is lost";
        // Machines would go to the one between, where nobody tried the case.
        list("", &[]);
        let (ok, bad, _) = mark(&["--works-on", "v2-2.0.5", "--case", case]);
        assert!(!ok && bad == Ok(None));
        // One that is marked itself is no release to go back to.
        list("> **Bad release.** Works on v2-2.0.5. Case: x", &[]);
        let (ok, bad, _) = mark(&["--works-on", "v2-2.0.6", "--case", case]);
        assert!(!ok && bad == Ok(None));
        // Machines would go to a newer one, where the case must be tried too.
        list("", &["v2-2.0.8", "v2-2.0.10"]);
        for fixed in [&[][..], &["--fixed-in", "v2-2.0.8"]] {
            let args = [&["--works-on", "v2-2.0.6", "--case", case][..], fixed].concat();
            let (ok, bad, _) = mark(&args);
            assert!(!ok && bad == Ok(None), "{fixed:?}");
        }
        let fixed = [
            "--works-on",
            "v2-2.0.6",
            "--case",
            case,
            "--fixed-in",
            "v2-2.0.10",
        ];
        assert!(mark(&fixed).0);
        // Two in a row with the same fault are marked together, neither being good for the other.
        list("", &["v2-2.0.8"]);
        assert!(mark(&["v2-2.0.8", "--works-on", "v2-2.0.6", "--case", case]).0);
        assert!(!mark(&["v2-2.0.8", "--works-on", "v2-2.0.5", "--case", case]).0);
        // Marking it again replaces the mark.
        for (works_on, six) in [
            ("v2-2.0.5", "> **Bad release.** Works on v2-2.0.5. Case: x"),
            ("v2-2.0.6", ""),
        ] {
            list(six, &[]);
            let (ok, bad, kept) = mark(&["--works-on", works_on, "--case", case]);
            assert!(ok, "{kept}");
            let bad = bad.unwrap().unwrap();
            assert_eq!(bad.works_on, works_on);
            assert_eq!(bad.case, "a message sent during a restart is lost");
        }
        let (ok, _, kept) = mark(&["--works-on", "v2-2.0.8", "--case", case]);
        assert!(!ok && kept.contains("Works on v2-2.0.6"), "{kept}");
        let (ok, bad, kept) = mark(&["--clear"]);
        assert!(ok);
        assert_eq!(bad, Ok(None));
        assert_eq!(kept, "## What's Changed\n* A fix\n");
    }
}
