//! Doctor's `bluebubbles fixes` line: whether an update of BlueBubbles took our two fixes out of
//! its Messages helper (`ourostack/bluebubbles-helper`, branch `ouro`). Only a Mac where they were
//! installed has the line, and the folder their installer keeps is how it is told.

use crate::doctor_report::Line;
use serde_json::Value;
use std::io::ErrorKind;
use std::path::Path;

pub(crate) const AREA: &str = "bluebubbles fixes";
pub(crate) const APP: &str = "/Applications/BlueBubbles.app";
/// What our build writes into the helper, and BlueBubbles' own doesn't have.
const OURS: &[u8] = b"ouro-helper:";

const README: &str = "https://github.com/ourostack/bluebubbles-helper/tree/ouro/ouro#readme";

/// Whether the agent that `report` is about texts through this Mac.
pub(crate) fn texts_here(report: &Value) -> bool {
    let senses = report["senses"].as_array();
    senses
        .into_iter()
        .flatten()
        .any(|s| s["sense"] == "imessage" && s["runs_on"].is_null())
}

/// The line for the Mac whose home is `home` and whose BlueBubbles is `app`. `None` when our fixes
/// were never installed there. `redact` takes secrets out of what the log said.
pub(crate) fn line(home: &Path, app: &Path, redact: impl Fn(&str) -> String) -> Option<Line> {
    let folder = home.join("Library/Application Support/ouro-bluebubbles");
    if !folder.is_dir() {
        return None;
    }
    let helper =
        app.join("Contents/Resources/appResources/private-api/macos11/BlueBubblesHelper.dylib");
    let found = match std::fs::read(&helper) {
        Ok(bytes) if bytes.windows(OURS.len()).any(|w| w == OURS) => {
            return Some(Line::green(AREA, "our helper is in BlueBubbles"));
        }
        Ok(_) => "BlueBubbles' helper isn't ours, so replies may get lost behind typing dots and arrive without bold or italic".to_string(),
        Err(why) if why.kind() == ErrorKind::NotFound => {
            format!("there is no helper at {}, so BlueBubbles has to be installed again first", helper.display())
        }
        // It may well be ours, so this is neither a fault nor proof that one has gone.
        Err(why) => {
            return Some(Line {
                unread: true,
                ..Line::green(AREA, format!("can't read {}: {why}", helper.display()))
            });
        }
    };
    let log = std::fs::read(folder.join("install.log")).unwrap_or_default();
    let log = String::from_utf8_lossy(&log);
    let last = log.lines().map(str::trim).rfind(|l| !l.is_empty());
    let log = match last {
        Some(last) => format!("the last line of its install.log: {}", redact(last)),
        None => "its install.log says nothing".to_string(),
    };
    let folder = folder.display();
    Some(Line {
        ok: false,
        fix: Some(format!(
            "on the Mac this line is about: after an update the `bot.ouro.bluebubbles-fixes` job puts our helper back, which took 8 minutes on a busy Mac. If it hasn't, read `{folder}/install.log`. If that says it doesn't know BlueBubbles' new helper, check whether that one has both fixes: if so, this Mac can run BlueBubbles as it comes. Otherwise install our latest release as {README} says, which restarts Messages and can restart BlueBubbles. If this Mac should run BlueBubbles as it comes, run `\"{folder}/install.sh\" --undo`, do what it says if it kept nothing for this version, and only then delete that folder"
        )),
        actor: Some("agent-runnable".into()),
        // The log moves on while the problem stays the same.
        problem: Some("our helper isn't in BlueBubbles".into()),
        ..Line::green(AREA, format!("{found}; {log}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A made-up home and app. Nothing here touches the real ones.
    struct Mac(tempfile::TempDir);

    impl Mac {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn write(&self, path: &str, bytes: &[u8]) {
            let path = self.0.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }

        fn helper(&self, bytes: &[u8]) {
            self.write(
                "BlueBubbles.app/Contents/Resources/appResources/private-api/macos11/BlueBubblesHelper.dylib",
                bytes,
            );
        }

        fn log(&self, text: &str) {
            self.write(
                "Library/Application Support/ouro-bluebubbles/install.log",
                text.as_bytes(),
            );
        }

        fn line(&self) -> Option<Line> {
            let home = self.0.path();
            line(home, &home.join("BlueBubbles.app"), |s| {
                s.replace("made-up-secret", "[redacted]")
            })
        }
    }

    const STOCK: &[u8] = b"\xcf\xfa\xed\xfe\x00BlueBubblesHelper 0.0.21\x00\xff";
    const OUR_BUILD: &[u8] = b"\xcf\xfa\xed\xfe\x00\xffouro-helper: a made-up build\x00\xff";

    #[test]
    fn a_mac_that_runs_bluebubbles_as_it_comes_has_no_line() {
        let mac = Mac::new();
        assert!(mac.line().is_none(), "no BlueBubbles either");
        mac.helper(STOCK);
        assert!(mac.line().is_none());
    }

    #[test]
    fn our_helper_is_fine_and_an_update_that_drops_it_warns_with_the_last_log_line() {
        let mac = Mac::new();
        mac.log("2026-12-29 10:00:00 helper: ours is in\n2026-12-29 10:01:00 couldn't, made-up-secret\n\n");
        mac.helper(OUR_BUILD);
        let fine = mac.line().unwrap();
        assert!(fine.ok && !fine.unproven() && fine.fix.is_none());

        mac.helper(STOCK);
        let red = mac.line().unwrap();
        assert!(!red.ok);
        assert!(
            red.says
                .contains("install.log: 2026-12-29 10:01:00 couldn't, [redacted]"),
            "{}",
            red.says
        );
        assert!(!red.says.contains("10:00:00"), "{}", red.says);
        assert!(red.fix.as_ref().unwrap().contains("--undo"));

        // Put back, it is fine again.
        mac.helper(OUR_BUILD);
        assert!(mac.line().unwrap().ok);
    }

    #[test]
    fn a_missing_or_empty_log_still_warns_and_a_later_log_line_is_the_same_problem() {
        let mac = Mac::new();
        mac.write(
            "Library/Application Support/ouro-bluebubbles/install.sh",
            b"",
        );
        mac.helper(STOCK);
        let absent = mac.line().unwrap();
        assert!(!absent.ok);
        assert!(absent.says.contains("says nothing"), "{}", absent.says);
        mac.log(" \n");
        assert_eq!(mac.line().unwrap().says, absent.says);
        mac.log("something new\n");
        let later = mac.line().unwrap();
        assert_ne!(later.says, absent.says);
        assert_eq!(later.problem, absent.problem);
    }

    #[test]
    fn no_helper_at_all_warns_and_one_that_cannot_be_read_is_unproven() {
        let mac = Mac::new();
        mac.log("gone\n");
        let gone = mac.line().unwrap();
        assert!(!gone.ok && gone.says.contains("there is no helper at"));
        // A folder where the file should be: there, and not readable as one.
        std::fs::create_dir_all(mac.0.path().join(
            "BlueBubbles.app/Contents/Resources/appResources/private-api/macos11/BlueBubblesHelper.dylib",
        ))
        .unwrap();
        assert!(mac.line().unwrap().unproven());
    }

    #[test]
    fn only_an_agent_that_texts_through_this_mac_is_told() {
        let senses =
            |sense, runs_on: Value| json!({"senses": [{"sense": sense, "runs_on": runs_on}]});
        assert!(texts_here(&senses("imessage", json!(null))));
        assert!(!texts_here(&senses("imessage", json!("studio"))));
        assert!(!texts_here(&senses("mail", json!(null))));
        assert!(!texts_here(&json!({})));
    }
}
