//! Doctor's `tools` line: every program this agent needs that this Mac lacks, in one place, so a
//! Mac an agent just moved to says what is missing before something needs it.

use crate::doctor_report::Line;
use ouro_core::tools::{Tools, Waiting};
use ouro_daemon::{Daemon, sense_bridge::voice_note_transcriber};

pub(crate) struct Missing {
    name: &'static str,
    without: &'static str,
    state: State,
}

enum State {
    /// The daemon downloads it.
    Downloads(Waiting),
    /// Someone installs it, like this.
    Install(&'static str),
    /// The same, and `ouro-v2` runs without it.
    Optional(&'static str),
}

pub(crate) fn missing(daemon: &Daemon) -> Vec<Missing> {
    let agent = &daemon.bundle().agent;
    let ear = voice_note_transcriber(&daemon.bundle().root().join("state"));
    let mut found = Vec::new();
    let mut add = |name, without, state: Option<State>| {
        found.extend(state.map(|state| Missing {
            name,
            without,
            state,
        }));
    };
    let downloads = |name| ear.tools.waiting(name).map(State::Downloads);
    add("node", "Desk and other tool servers", downloads("node"));
    if agent.senses.values().any(|sense| sense.enabled) {
        add("ffmpeg", "seeing videos", downloads("ffmpeg"));
        add("ffprobe", "seeing videos", downloads("ffprobe"));
        add(
            "whisper-cli",
            "hearing voice notes",
            downloads("whisper-cli"),
        );
        let model = ear.waiting_for_model().map(State::Downloads);
        add("the whisper model", "hearing voice notes", model);
    }
    let how = "install Apple's command line tools with `xcode-select --install`, which asks on the Mac's screen";
    let git = (!has_git(&ear.tools)).then_some(State::Install(how));
    add("git", "getting Desk and syncing the agent", git);
    let how = "get it from cli.github.com, then `gh auth login`";
    let gh = ear.tools.find("gh").is_err();
    add("gh", "reading GitHub", gh.then_some(State::Optional(how)));
    let no_ouro = crate::user_home_dir().is_some_and(|h| !h.join(".ouro-cli/bin/ouro").exists());
    let how = "`npx ouro.bot@latest` installs it";
    let ouro = (no_ouro && agent.vault.email.is_some()).then_some(State::Optional(how));
    add(
        "ouro",
        "getting a lost credential back from the vault",
        ouro,
    );
    found
}

/// Every Mac has a `/usr/bin/git`, which only offers to install the real one until
/// `xcode-select` has a folder for it.
fn has_git(tools: &Tools) -> bool {
    let apples = std::path::Path::new("/usr/bin/git");
    tools.find("git").is_ok_and(|git| git != apples)
        || std::process::Command::new("/usr/bin/xcode-select")
            .arg("-p")
            .output()
            .is_ok_and(|out| out.status.success())
}

/// Red when something `ouro-v2` can't do its work without is missing and isn't on its way.
pub(crate) fn line(missing: &[Missing]) -> Line {
    if missing.is_empty() {
        return Line::green("tools", "this Mac has every program the agent needs");
    }
    // One thing is downloaded after another, so an earlier failure waits for its turn.
    let coming = (missing.iter()).any(|m| matches!(m.state, State::Downloads(Waiting::Coming(_))));
    let mut says = Vec::new();
    let mut fixes = Vec::new();
    for m in missing {
        let (state, fix) = match &m.state {
            State::Downloads(Waiting::Coming(bytes)) => {
                let so_far = format!("downloading, {} MB so far", bytes / 1_000_000);
                (so_far, None)
            }
            State::Downloads(_) if coming => ("waits for its download".into(), None),
            State::Downloads(Waiting::Failed(why)) => (
                why.clone(),
                Some("clear what stops the download; a running daemon tries it every minute"),
            ),
            State::Downloads(Waiting::NotStarted) => (
                "not downloaded".into(),
                Some("`ouro-v2 restart` downloads what the daemon can get itself"),
            ),
            State::Install(how) => ("not installed".into(), Some(*how)),
            State::Optional(how) => (format!("not installed; {how}"), None),
        };
        says.push(format!("{} for {} ({state})", m.name, m.without));
        fixes.extend(fix.filter(|fix| !fixes.contains(fix)));
    }
    let says = format!("this Mac lacks {}", says.join("; "));
    if fixes.is_empty() {
        return Line::green("tools", says);
    }
    Line {
        area: "tools".into(),
        says,
        fix: Some(fixes.join("; ")),
        actor: Some("agent-runnable".into()),
        // Which ones are missing changes as they come in, while it stays one problem.
        problem: Some("programs missing".into()),
        ..Line::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lacking(all: Vec<(&'static str, State)>) -> Line {
        let all = all.into_iter().map(|(name, state)| Missing {
            name,
            without: "work",
            state,
        });
        line(&all.collect::<Vec<_>>())
    }

    #[test]
    fn everything_missing_is_named_and_a_stuck_download_says_why() {
        assert!(lacking(vec![]).ok);
        let stuck = "could not download ggml.bin: curl: (6) Could not resolve host";
        let red = lacking(vec![
            ("node", State::Downloads(Waiting::NotStarted)),
            (
                "the whisper model",
                State::Downloads(Waiting::Failed(stuck.into())),
            ),
            ("git", State::Install("install git")),
            ("gh", State::Optional("get gh")),
        ]);
        assert!(!red.ok);
        for part in [
            "node for work (not downloaded)",
            stuck,
            "gh for work (not installed; get gh)",
        ] {
            assert!(red.says.contains(part), "{}", red.says);
        }
        let fix = red.fix.unwrap_or_default();
        for part in ["`ouro-v2 restart`", "every minute", "install git"] {
            assert!(fix.contains(part), "{fix}");
        }
        assert!(!fix.contains("get gh"), "{fix}");
        assert!(lacking(vec![("gh", State::Optional("get gh"))]).ok);
    }

    #[test]
    fn a_mac_that_is_still_downloading_is_not_a_problem() {
        let green = lacking(vec![
            ("ffmpeg", State::Downloads(Waiting::Coming(42_000_000))),
            (
                "whisper-cli",
                State::Downloads(Waiting::Failed("no network".into())),
            ),
            ("the whisper model", State::Downloads(Waiting::NotStarted)),
        ]);
        assert!(green.ok && green.fix.is_none());
        assert!(green.says.contains("42 MB so far"), "{}", green.says);
        assert!(
            green.says.contains("waits for its download"),
            "{}",
            green.says
        );
    }
}
