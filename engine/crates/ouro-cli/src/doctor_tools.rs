//! Doctor's `tools` line: what the agent needs on this computer before a file arrives.

use crate::doctor_report::Line;
use ouro_core::exec::OutputOnceEnded;
use ouro_core::tools::{Tools, Waiting};
use ouro_daemon::ActionName;
use ouro_daemon::Daemon;
use ouro_daemon::hands::messages;
use ouro_daemon::heart::copies::For;
use ouro_daemon::installation::give_access;
use ouro_daemon::sense_bridge::{Transcriber, Whisper, brings_files, voice_note_transcriber};
use ouro_daemon::senses::peers::this_kvm;
use ouro_mind::SenseConfig;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// Whether someone can send an agent with these senses a photo or a video.
pub(crate) fn gets_files(senses: &BTreeMap<String, SenseConfig>) -> bool {
    (senses.iter()).any(|(name, sense)| sense.enabled && brings_files(name))
}

pub(crate) fn photo_report(
    status: Option<&Value>,
    local: impl FnOnce() -> Option<(String, Option<Waiting>)>,
    download: impl FnOnce() -> Option<Waiting>,
) -> (Line, Value) {
    let Some(checked) = status
        .map(|s| &s["senses"]["photo_setup"])
        .filter(|c| c.get("missing").is_some())
    else {
        return linux_photos(local());
    };
    let missing = checked["missing"].as_str().map(|why| {
        let state = match (download(), checked["failure"].as_str()) {
            (Some(Waiting::Coming(bytes)), _) => Some(Waiting::Coming(bytes)),
            (_, Some(error)) => Some(Waiting::Failed(error.into())),
            (state, None) => state,
        };
        (why.to_string(), state)
    });
    linux_photos(missing)
}

fn linux_photos(missing: Option<(String, Option<Waiting>)>) -> (Line, Value) {
    let Some((mut says, waiting)) = missing else {
        return (
            Line::green("tools", "ffmpeg and ffprobe are ready for iPhone photos"),
            json!([]),
        );
    };
    let fix = if let Some(waiting) = waiting {
        let (state, fix) = Missing::download(&waiting, false);
        says.push_str(&format!("; {state}"));
        if matches!(waiting, Waiting::Failed(_)) {
            Some(
                "check that ~/.ouro-cli/tools is writable and has room, GitHub is reachable and curl, tar and xz can run; the daemon tries again within a minute, or after a day if the error names a file to delete to try sooner",
            )
        } else {
            fix
        }
    } else {
        Some("put both programs together on the daemon's PATH")
    };
    let items = json!([{"name": "ffmpeg and ffprobe", "problem": says, "fix": fix}]);
    (tools_line(says, fix.map(String::from)), items)
}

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

pub(crate) fn missing(daemon: &Daemon, home: Option<&Path>) -> Vec<Missing> {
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
    if gets_files(&agent.senses) {
        add("ffmpeg", "seeing videos", downloads("ffmpeg"));
        add("ffprobe", "seeing videos", downloads("ffprobe"));
    }
    for (name, waiting) in to_hear(&ear) {
        add(name, "hearing voice notes", waiting.map(State::Downloads));
    }
    let how = "install Apple's command line tools with `xcode-select --install`, which asks on the Mac's screen";
    let git = (!has_git(&ear.tools)).then_some(State::Install(how));
    add("git", "getting Desk and syncing the agent", git);
    let how = "get it from cli.github.com, then `gh auth login`";
    let gh = ear.tools.find("gh").is_err();
    add("gh", "reading GitHub", gh.then_some(State::Optional(how)));
    let no_ouro = home.is_some_and(|h| {
        !h.join(".ouro-cli/bin/ouro").exists()
            && !crate::one_name::starts_this(&h.join(".local/bin/ouro"))
    });
    let how = "`npx ouro.bot@latest` installs it";
    let ouro = (no_ouro && agent.vault.email.is_some()).then_some(State::Optional(how));
    add(
        "ouro",
        "getting a lost credential back from the vault",
        ouro,
    );
    found
}

/// What hearing waits for. It comes with the first voice note, so nothing is missing before a download began.
fn to_hear(ear: &Whisper) -> Vec<(&'static str, Option<Waiting>)> {
    if !ear.begun() {
        return Vec::new();
    }
    vec![
        ("whisper-cli", ear.tools.waiting("whisper-cli")),
        ("the whisper model", ear.waiting_for_model()),
    ]
}

/// A tool that needs something only one of the agent's Macs may have.
pub(crate) struct OneMac {
    pub line: Line,
    /// Whether it is known not to work, from here or through another of the agent's machines.
    pub lacking: bool,
    /// What to know of other logins on this Mac that offer theirs. `line` says it too.
    pub offer: Option<String>,
}

/// `copies` is what the report says of the agent's machines.
pub(crate) fn one_mac(
    daemon: &Daemon,
    home: Option<&Path>,
    status: Option<&Value>,
    copies: &Value,
    probe: bool,
) -> Vec<OneMac> {
    let senses = &daemon.bundle().agent.senses;
    let texts = senses.get("imessage").is_some_and(|s| s.enabled);
    let people = texts.then(|| whereabouts(status, copies)).flatten();
    let chats = home.and_then(|home| read_chat(home, copies, probe, texts));
    people.into_iter().chain(chats).collect()
}

fn works(tool: For, says: impl Into<String>) -> OneMac {
    let line = Line::green(tool.tool(), says);
    OneMac {
        line,
        lacking: false,
        offer: None,
    }
}

fn unknown(tool: For, says: &str) -> OneMac {
    let mut found = works(tool, says);
    found.line.unread = true;
    found
}

fn broken(tool: For, says: &str, fix: String, person: bool) -> OneMac {
    let mut found = works(tool, says);
    found.line.ok = false;
    found.line.fix = Some(fix);
    let actor = if person {
        "human-required"
    } else {
        "agent-runnable"
    };
    found.line.actor = Some(actor.into());
    found.lacking = true;
    found
}

/// `whereabouts`, for an agent people text. `None` when its sense isn't here and no other machine
/// says it can: the sense's own line covers that.
fn whereabouts(status: Option<&Value>, copies: &Value) -> Option<OneMac> {
    let tool = For::Whereabouts;
    let Some(status) = status else {
        return Some(unknown(tool, "not known while the daemon doesn't answer"));
    };
    let mut senses = status["senses"]["senses"].as_array()?.iter();
    let sense = senses.find(|s| s["id"] == "imessage")?;
    let elsewhere = elsewhere(copies, tool);
    if sense["connected"] != true {
        return elsewhere;
    }
    let Some(cannot) = sense["health"]["cannot"].as_array() else {
        return Some(unknown(
            tool,
            "the iMessage sense hasn't said yet whether it can look in Find My",
        ));
    };
    if !cannot
        .iter()
        .any(|a| a == ActionName::PersonLocate.as_str())
    {
        return Some(works(tool, "this Mac can look in Find My"));
    }
    // Another Mac may do it when none of their notes could be read.
    let blind = copies["unread"].is_string();
    let up = elsewhere.filter(|there| there.line.ok && !there.line.unread);
    let mut found = up.unwrap_or_else(|| {
        let kvm = this_kvm();
        let fix = give_access(
            "System & App Protection Override (Accessibility before macOS 27)",
            "add ~/.local/bin/sense-imessage (Cmd-Shift-G takes a path) for the Find My app only, Always",
            kvm.as_deref(),
        );
        broken(tool, "macOS doesn't permit the iMessage sense to look in Find My", fix, kvm.is_none())
    });
    if blind {
        found.line.ok = true;
        found.line.unread = true;
        found.line.says +=
            "; whether another machine can isn't known, since their notes can't be read from here";
    }
    Some(found)
}

/// `read_chat`, by every reader on this Mac: this login's own, and those of logins that let it in.
/// One that fails is red whatever the others say, since what they say is only that they are set
/// up. `None` when no machine has one and nobody texts the agent.
fn read_chat(home: &Path, copies: &Value, probe: bool, texts: bool) -> Option<OneMac> {
    let tool = For::ReadChat;
    let now = ouro_core::Clock::now_ms(&ouro_core::SystemClock);
    let own = own_reader(home, probe, now);
    let others = messages::offered(home, this_kvm, now, probe);
    let others = others.into_iter().map(|other| {
        let login = other.login;
        match other.found {
            Ok(None) => unknown(
                tool,
                &format!("`{login}`'s login is set up; `ouro-v2 doctor --probe` tries it"),
            ),
            Ok(Some(fresh)) => works(tool, format!("this Mac reads `{login}`'s chats, {fresh}")),
            // Only someone in that login can do anything about it.
            Err(why) => broken(
                tool,
                &format!("can't read `{login}`'s Messages from their login on this Mac"),
                why,
                true,
            ),
        }
    });
    let here: Vec<OneMac> = own.into_iter().chain(others).collect();
    let found = joined(here).or_else(|| {
        elsewhere(copies, tool).or_else(|| {
            let how = "no machine says it can read your person's own chats; `ouro-v2 connect-messages` does that on the Mac where they, not you, are signed in to Messages";
            let mut found = works(tool, how);
            found.lacking = true;
            texts.then_some(found)
        })
    });
    let Some(offer) = messages::unanswered(home) else {
        return found;
    };
    let mut found = found.unwrap_or_else(|| {
        let mut none = works(tool, "nothing reads your person's own chats yet");
        none.lacking = true;
        none
    });
    found.line.says += &format!(". {offer}");
    found.offer = Some(offer);
    Some(found)
}

/// The reader of the login the agent runs as, if it was ever set up.
fn own_reader(home: &Path, probe: bool, now_ms: u64) -> Option<OneMac> {
    let tool = For::ReadChat;
    if !messages::is_set_up(home) {
        return messages::was_installed(home).then(|| {
            broken(
                tool,
                "the Messages reader is installed here but its socket is missing",
                "open the macOS login where Messages was connected; if it is already open, run `ouro-v2 connect-messages` in that login".into(),
                true,
            )
        });
    }
    if !probe {
        return Some(unknown(
            tool,
            "set up here; `ouro-v2 doctor --probe` tries it",
        ));
    }
    Some(match messages::tried(home, this_kvm, now_ms) {
        Ok(fresh) => works(
            tool,
            format!("this Mac reads your person's own chats, {fresh}"),
        ),
        Err(why) => {
            let says = if messages::needs_access(&why) {
                "set up here, but macOS doesn't permit it to read Messages"
            } else {
                "set up here, but not answering"
            };
            let person = messages::needs_person(&why);
            broken(tool, says, why, person)
        }
    })
}

/// One line for them all, since a report has one for each tool. It is red when one is, and which
/// ones are is its problem: how fresh the others are changes meanwhile.
fn joined(mut all: Vec<OneMac>) -> Option<OneMac> {
    if all.len() < 2 {
        return all.pop();
    }
    let lines = || all.iter().map(|one| &one.line);
    let says = |lines: Vec<&Line>| {
        let says: Vec<&str> = lines.iter().map(|l| l.says.as_str()).collect();
        says.join("; ")
    };
    let red: Vec<&Line> = lines().filter(|l| !l.ok).collect();
    let person = red
        .iter()
        .any(|l| l.actor.as_deref() == Some("human-required"));
    let fixes: Vec<&str> = red.iter().filter_map(|l| l.fix.as_deref()).collect();
    let everything = says(lines().collect());
    let mut found = match red.is_empty() {
        true => works(For::ReadChat, everything),
        false => broken(For::ReadChat, &everything, fixes.join(" "), person),
    };
    found.line.problem = (!red.is_empty()).then(|| says(red.clone()));
    found.line.unread = lines().any(|l| l.unread);
    found.lacking = all.iter().all(|one| one.lacking);
    Some(found)
}

/// What the agent's other machines say of `tool`: one does it, one that did has gone quiet, or one
/// is too old to say. `None` when none of them has it.
fn elsewhere(copies: &Value, tool: For) -> Option<OneMac> {
    if copies["unread"].is_string() {
        let says = "not known: the notes of the agent's other machines can't be read from here";
        return Some(unknown(tool, says));
    }
    let others = || {
        let all = copies.as_array().into_iter().flatten();
        all.filter(|c| c["here"] != true && c["unreadable"] != true)
    };
    let does = |c: &&Value| {
        let answers = c["answers"].as_array();
        answers.is_some_and(|all| all.iter().any(|t| t == tool.tool()))
    };
    let name = |c: &Value| c["name"].as_str().unwrap_or("another machine").to_string();
    if let Some(up) = others().find(|c| c["alive"] == true && does(c)) {
        return Some(works(tool, format!("{} does it", name(up))));
    }
    if let Some(quiet) = others().find(does) {
        let name = name(quiet);
        let says = format!("only {name} can do it, and it isn't answering");
        let fix = format!("bring {name} back: it has to be on, online and running `ouro-v2`");
        return Some(broken(tool, &says, fix, false));
    }
    let old = others().find(|c| c["alive"] == true && c["answers"].is_null())?;
    let says = format!("{}'s Ouro is too old to say whether it can", name(old));
    Some(unknown(tool, &says))
}

/// Every Mac has a `/usr/bin/git`, which only offers to install the real one until
/// `xcode-select` has a folder for it.
fn has_git(tools: &Tools) -> bool {
    let apples = std::path::Path::new("/usr/bin/git");
    tools.find("git").is_ok_and(|git| git != apples)
        || std::process::Command::new("/usr/bin/xcode-select")
            .arg("-p")
            .output_once_ended()
            .is_ok_and(|out| out.status.success())
}

impl Missing {
    /// How it stands, and what fixes that. `coming` is whether a download is under way.
    fn reads(&self, coming: bool) -> (String, Option<&'static str>) {
        match &self.state {
            State::Downloads(waiting) => Self::download(waiting, coming),
            State::Install(how) => ("not installed".into(), Some(*how)),
            State::Optional(how) => (format!("not installed; {how}"), None),
        }
    }

    fn download(waiting: &Waiting, coming: bool) -> (String, Option<&'static str>) {
        match waiting {
            Waiting::Coming(bytes) => {
                let so_far = format!("downloading, {} MB so far", bytes / 1_000_000);
                (so_far, None)
            }
            _ if coming => ("waits for its download".into(), None),
            Waiting::Failed(why) => (
                why.clone(),
                Some(
                    "clear what stops the download; a running daemon tries it every minute, or after a day if the error names a file to delete to try sooner",
                ),
            ),
            Waiting::NotStarted => (
                "not downloaded".into(),
                Some("`ouro-v2 restart` downloads what the daemon can get itself"),
            ),
        }
    }
}

/// Every tool that doesn't work here or through another machine, for a move to compare two Macs by.
pub(crate) fn to_json(missing: &[Missing], one_mac: &[OneMac]) -> Value {
    let coming = coming(missing);
    let programs = missing.iter().map(|m| {
        let (problem, fix) = m.reads(coming);
        json!({"name": m.name, "problem": format!("{} for {}", problem, m.without), "fix": fix})
    });
    let lacking = one_mac.iter().filter(|t| t.lacking).map(|t| &t.line);
    let tools = lacking.map(|l| json!({"name": l.area, "problem": l.says, "fix": l.fix}));
    programs.chain(tools).collect()
}

/// Whether a download is under way. One comes after another, so an earlier failure waits its turn.
fn coming(missing: &[Missing]) -> bool {
    (missing.iter()).any(|m| matches!(m.state, State::Downloads(Waiting::Coming(_))))
}

/// Red when something `ouro-v2` can't do its work without is missing and isn't on its way.
pub(crate) fn line(missing: &[Missing]) -> Line {
    if missing.is_empty() {
        return Line::green("tools", "this Mac has every program the agent needs");
    }
    let coming = coming(missing);
    let mut says = Vec::new();
    let mut fixes = Vec::new();
    for m in missing {
        let (state, fix) = m.reads(coming);
        says.push(format!("{} for {} ({state})", m.name, m.without));
        fixes.extend(fix.filter(|fix| !fixes.contains(fix)));
    }
    let says = format!("this Mac lacks {}", says.join("; "));
    tools_line(says, (!fixes.is_empty()).then(|| fixes.join("; ")))
}

fn tools_line(says: String, fix: Option<String>) -> Line {
    if fix.is_none() {
        return Line::green("tools", says);
    }
    Line {
        area: "tools".into(),
        says,
        fix,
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
    fn only_an_agent_that_can_be_sent_photos_needs_what_opens_them() {
        let with = |id: &str, enabled| {
            let on = [("cli", true), (id, enabled)].map(|(id, enabled)| {
                let settings = serde_json::Map::new();
                (id.to_string(), SenseConfig { enabled, settings })
            });
            gets_files(&BTreeMap::from(on))
        };
        for quiet in ["cli", "events", "mail", "voice"] {
            assert!(!with(quiet, true), "{quiet}");
        }
        for brings in [
            "imessage",
            "telegram",
            "teams",
            "a2a",
            "ahp",
            "one-made-later",
        ] {
            assert!(with(brings, true), "{brings}");
            assert!(!with(brings, false), "{brings} is off");
        }
    }

    #[test]
    fn linux_photos_use_the_daemons_result_even_when_the_shell_has_different_tools() {
        let status = json!({"senses": {"photo_setup": {"missing": "iPhone photos need ffmpeg", "failure": "cannot prepare the tools folder"}}});
        let (blocked, _) = photo_report(Some(&status), || None, || Some(Waiting::NotStarted));
        assert!(!blocked.ok);
        assert!(blocked.says.contains("cannot prepare the tools folder"));
        assert!(blocked.says.contains("iPhone photos"));
        let ready = json!({"senses": {"photo_setup": {"missing": null}}});
        let absent = || Some(("ffmpeg is missing".into(), None));
        assert!(photo_report(Some(&ready), absent, || None).0.ok);
        assert!(!photo_report(Some(&json!({})), absent, || None).0.ok);
    }

    #[test]
    fn linux_photos_report_the_failed_download_and_what_to_do_in_both_formats() {
        let (report, json) = linux_photos(Some((
            "iPhone photos need ffmpeg and ffprobe 7.1 or later; found ffprobe 6.1.1".into(),
            Some(Waiting::Failed("curl: connection refused".into())),
        )));
        assert!(!report.ok);
        for words in [
            "iPhone photos",
            "7.1",
            "ffprobe 6.1.1",
            "connection refused",
        ] {
            assert!(report.says.contains(words), "{}", report.says);
            assert!(
                json[0]["problem"].as_str().unwrap().contains(words),
                "{json}"
            );
        }
        assert!(!report.says.contains("Mac"));
        assert!(report.fix.unwrap().contains("tries again within a minute"));
        assert_eq!(json.as_array().unwrap().len(), 1);
        assert_eq!(json[0]["name"], "ffmpeg and ffprobe");
        let (none, _) = linux_photos(Some(("ffmpeg is missing".into(), None)));
        assert!(none.fix.unwrap().contains("PATH"));
        let (coming, _) = linux_photos(Some((
            "ffmpeg is missing".into(),
            Some(Waiting::Coming(5_000_000)),
        )));
        assert!(coming.ok && coming.says.contains("5 MB"));
        let (ready, missing) = linux_photos(None);
        assert!(ready.ok && missing == json!([]));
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
    fn the_model_is_missing_once_a_voice_note_asked_for_it_until_it_is_here() {
        let home = tempfile::tempdir().unwrap();
        let mut ear = Whisper::new(vec![home.path().into()]);
        ear.tools.dirs = vec![home.path().into()];
        ear.tools.builds.clear();
        let model = |ear: &Whisper| to_hear(ear).pop().and_then(|(_, waiting)| waiting);
        assert!(to_hear(&ear).is_empty(), "nobody has asked");

        let part = home.path().join(format!("{}.part", ear.model.sha256));
        std::fs::write(&part, "some").unwrap();
        assert_eq!(model(&ear), Some(Waiting::Coming(4)));

        // Stopped long ago, and a full disk kept it from saying why.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let file = std::fs::File::options().write(true).open(&part).unwrap();
        file.set_modified(old).unwrap();
        assert_eq!(model(&ear), Some(Waiting::NotStarted));

        let name = "ggml-large-v3-turbo-q5_0";
        std::fs::write(home.path().join(format!("{name}.why")), "no network").unwrap();
        assert_eq!(model(&ear), Some(Waiting::Failed("no network".into())));
        std::fs::write(home.path().join(format!("{name}.bin")), "a model").unwrap();
        assert!(to_hear(&ear).is_empty());
    }

    #[test]
    fn finding_people_is_red_only_when_no_machine_can() {
        let sense = |connected: bool, health: Value| json!({"senses": {"senses": [{"id": "imessage", "connected": connected, "health": health}]}});
        let copies = |alive: bool| {
            json!([
                {"name": "here", "here": true, "alive": true, "answers": ["whereabouts"]},
                {"name": "old", "here": false, "alive": true, "answers": null},
                {"name": "studio", "here": false, "alive": alive, "answers": ["whereabouts"]},
            ])
        };
        let look = |status: &Value, alive| whereabouts(Some(status), &copies(alive));
        let can = look(&sense(true, json!({"cannot": []})), false).unwrap();
        assert!(can.line.ok && !can.line.unread && !can.lacking);

        // Its own line covers a sense that is down, or runs on another machine.
        let away = sense(false, json!(null));
        assert!(whereabouts(Some(&away), &json!([])).is_none());
        assert_eq!(look(&away, true).unwrap().line.says, "studio does it");

        // Not known proves nothing, so it clears nothing.
        let fresh = look(&sense(true, json!(null)), false).unwrap();
        assert!(fresh.line.ok && fresh.line.unread);
        assert!(whereabouts(None, &copies(true)).unwrap().line.unread);

        let withheld = sense(true, json!({"cannot": ["person.locate"]}));
        assert!(look(&withheld, true).unwrap().line.ok);
        let red = look(&withheld, false).unwrap();
        assert!(!red.line.ok && red.line.says.contains("permit"));
        assert!(red.line.fix.as_ref().unwrap().contains("sense-imessage"));
        let blind = json!({"unread": "git: gone"});
        let unseen = whereabouts(Some(&withheld), &blind).unwrap();
        assert!(unseen.line.ok && unseen.line.unread);
        assert!(unseen.line.says.contains("permit") && unseen.line.fix.is_some());
        let listed = to_json(&[], &[red, can]);
        assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
        assert_eq!(listed[0]["name"], "whereabouts");
    }

    #[test]
    fn a_mac_that_never_read_chats_is_not_red_and_names_the_one_that_does() {
        let home = tempfile::tempdir().unwrap();
        let read = |copies: Value, texts| read_chat(home.path(), &copies, true, texts);
        let none = read(json!([]), true).unwrap();
        assert!(none.line.ok && none.lacking);
        assert!(read(json!([]), false).is_none(), "nobody texts this agent");
        let studio = json!([{"name": "studio", "alive": true, "answers": ["read_chat"]}]);
        let there = read(studio, true).unwrap();
        assert!(there.line.says == "studio does it" && !there.lacking);

        // The one that has them went quiet, or can't say yet.
        let quiet = json!([{"name": "studio", "alive": false, "answers": ["read_chat"]}]);
        let gone = read(quiet, true).unwrap();
        assert!(!gone.line.ok && gone.lacking && gone.line.says.contains("only studio"));
        let old = json!([{"name": "studio", "alive": true, "answers": null}]);
        assert!(read(old, true).unwrap().line.unread);
    }

    #[test]
    fn an_installed_chat_reader_without_a_socket_needs_its_login_open() {
        let home = tempfile::tempdir().unwrap();
        let agents = home.path().join("Library/LaunchAgents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("bot.ouro.imsg.plist"), "").unwrap();
        let other = json!([{"name": "other", "alive": true, "answers": ["read_chat"]}]);
        for probe in [false, true] {
            let found = read_chat(home.path(), &other, probe, false).unwrap();
            assert!(!found.line.ok && found.lacking);
            let fix = found.line.fix.unwrap();
            assert!(
                fix.contains("login") && fix.contains("connect-messages"),
                "{fix}"
            );
        }
    }

    /// A folder of homes: the agent's, and another login's reader that lets it in, which says
    /// `answer` to everything.
    #[cfg(unix)]
    fn let_in(answer: Option<Value>) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::io::{BufRead, Write};
        use std::os::unix::{fs::MetadataExt, net::UnixListener};
        let homes = tempfile::tempdir().unwrap();
        let agent = homes.path().join("agent");
        std::fs::create_dir(&agent).unwrap();
        let me = agent.metadata().unwrap().uid();
        let theirs = homes
            .path()
            .join(format!("Shared/ouro-messages-{me}-for-{me}"));
        std::fs::create_dir_all(&theirs).unwrap();
        let only_owner = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&theirs, only_owner).unwrap();
        let id = std::process::Command::new("/usr/bin/id")
            .arg("-un")
            .output();
        let login = String::from_utf8(id.unwrap().stdout).unwrap();
        let reads = agent.join(".ouro-cli/imsg");
        std::fs::create_dir_all(&reads).unwrap();
        std::fs::write(reads.join("reads-from"), format!("{me} {login}")).unwrap();
        let listener = UnixListener::bind(theirs.join("sock")).unwrap();
        // Without an answer nobody listens, and the socket's file is still there.
        if let Some(answer) = answer {
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut asked = String::new();
                    let _ = std::io::BufReader::new(&stream).read_line(&mut asked);
                    let _ = writeln!(stream, "{answer}");
                }
            });
        }
        (homes, agent)
    }

    #[cfg(unix)]
    #[test]
    fn a_login_that_lets_the_agent_read_is_red_when_closed_and_says_how_fresh_it_is_when_open() {
        let (_homes, agent) = let_in(None);
        for probe in [false, true] {
            let closed = read_chat(&agent, &json!([]), probe, false).unwrap();
            assert!(!closed.line.ok && closed.lacking, "{}", closed.line.says);
            assert_eq!(closed.line.actor.as_deref(), Some("human-required"));
            let fix = closed.line.fix.unwrap();
            assert!(
                fix.contains("Sign in to it on this Mac and leave it open"),
                "{fix}"
            );
            assert!(fix.contains("connect-messages --for "), "{fix}");
        }

        let chats = json!([{"id": 1, "last_message_at": "2026-12-22T09:16:16Z"}]);
        let (_homes, agent) = let_in(Some(json!({"result": {"chats": chats.clone()}})));
        let unasked = read_chat(&agent, &json!([]), false, false).unwrap();
        assert!(unasked.line.ok && unasked.line.unread);
        let open = read_chat(&agent, &json!([]), true, false).unwrap();
        assert!(open.line.ok && !open.lacking, "{}", open.line.says);
        assert!(
            open.line
                .says
                .contains("newest message 2026-12-22T09:16:16Z ("),
            "{}",
            open.line.says
        );

        // One the agent never said yes to isn't asked, and isn't a problem.
        std::fs::remove_file(agent.join(".ouro-cli/imsg/reads-from")).unwrap();
        let offered = read_chat(&agent, &json!([]), true, false).unwrap();
        assert!(offered.line.ok && offered.lacking);
        let offer = offered.offer.unwrap();
        assert!(offer.contains("connect-messages --from "), "{offer}");
        let says = offered.line.says;
        assert!(says.contains("connect-messages --from "), "{says}");
        assert!(!says.contains("newest message"), "{says}");

        // This login's own reader is in the same line, and what is wrong with it is the problem.
        let (_homes, agent) = let_in(Some(json!({"result": {"chats": chats}})));
        let agents = agent.join("Library/LaunchAgents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("bot.ouro.imsg.plist"), "").unwrap();
        let both = read_chat(&agent, &json!([]), true, false).unwrap();
        assert!(!both.line.ok && !both.lacking);
        assert!(both.line.says.contains("socket is missing"));
        assert!(both.line.says.contains("newest message"));
        let problem = both.line.problem.unwrap();
        assert!(!problem.contains("newest message"), "{problem}");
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
