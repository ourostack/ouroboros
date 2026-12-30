//! Whether something keeps this Mac's line to Apple's push service open (ourostack/ouroboros#3791).
//!
//! That line can die without the Mac hearing of it, and texts then wait at Apple for up to 10
//! minutes. Housesitter's root job finds a dead line within a minute or so. `ouro-v2 doctor` and
//! `ouro connect imessage` say when a Mac that gets an agent's texts goes without it. A work Mac
//! does on purpose: the job sends packets of its own.

// launchd is macOS only; elsewhere the check runs only under test.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use ouro_daemon::heart::launchd;
use ouro_mind::{Diagnostic, RepairActor, Severity};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const LABEL: &str = "bot.ouro.housesitter.push-line";
/// The finding's code. Not an `imessage_` one, because those turn the `imessage` line red: an
/// update that turns a green line red is put back, and the old build wouldn't bring the job.
pub(crate) const UNWATCHED: &str = "apple_line_unwatched";
/// The finding's own line in doctor, there only while something is wrong.
pub(crate) const AREA: &str = "apple line";
/// Puts the job there or repairs it, also on a Mac with nothing else of Housesitter.
pub(crate) const INSTALL: &str =
    "npx --yes 'github:ourostack/housesitter#semver:*' push-line --install";
/// The program writes its file every 30 seconds while it listens.
const LISTENED_WITHIN: Duration = Duration::from_secs(10 * 60);
/// How long a sense that started may take to read this Mac's push traffic, which it does about
/// every 10 seconds. Chosen by the agent that wrote this check, 2026-12-30, fairly sure.
const FIRST_READ_MS: u64 = 60_000;

/// Runs a program that may hang, so doctor still answers.
fn timed(program: &str, args: &[&str]) -> Result<String, String> {
    // Chosen by the agent that wrote this check, 2026-12-30, fairly sure. launchctl gets the 5
    // seconds Housesitter gives it. profiles has taken 20 on a busy Mac, and gets less than
    // Housesitter's 60 because a doctor that reads another Mac's gives up after 90.
    let limit = Duration::from_secs(if program == "launchctl" { 5 } else { 40 });
    let mut command = Command::new(program);
    command.args(args);
    ouro_daemon::heart::git::run_until(command, None, limit, &AtomicBool::new(false))
}

/// Where the job and what decides about it are kept.
struct Places {
    plist: PathBuf,
    /// What the program writes. Only root reads it; anybody sees when it was written.
    known: PathBuf,
    /// Housesitter's settings, which say what sort of Mac this is.
    config: Option<PathBuf>,
}

impl Places {
    fn here() -> Self {
        let config = std::env::var_os("HOUSESITTER_CONFIG").filter(|at| !at.is_empty());
        let home = || Some(crate::user_home_dir()?.join(".config/housesitter/config.json"));
        Self {
            plist: format!("/Library/LaunchDaemons/{LABEL}.plist").into(),
            known: format!("/var/run/{LABEL}.json").into(),
            config: config.map(PathBuf::from).or_else(home),
        }
    }
}

/// What is wrong with the job, or `None` when it works or this Mac goes without it. An `Err` says
/// why nobody can tell which of the two it is.
fn problem(run: launchd::Runner<'_>, at: &Places) -> Option<Result<&'static str, &'static str>> {
    let not_listening = || {
        let written = std::fs::metadata(&at.known).and_then(|m| m.modified()).ok();
        // One written after now, by a clock that was set back, is fresh.
        let fresh = written.is_some_and(|w| w.elapsed().map_or(true, |ago| ago < LISTENED_WITHIN));
        (!fresh).then_some("the job that finds a dead one isn't listening")
    };
    let wrong = if !at.plist.exists() {
        "nothing finds a dead one"
    } else {
        match run("launchctl", &["print", &format!("system/{LABEL}")]) {
            Ok(job) if job.lines().any(|l| l == "\tstate = running") => not_listening()?,
            Ok(_) => "the job that finds a dead one isn't running",
            Err(why) if why.contains("Could not find service") => {
                "the job that finds a dead one isn't loaded"
            }
            // launchd said nothing about the job, so only its own file can speak for it.
            Err(_) => not_listening()?,
        }
    };
    match goes_without(run, at.config.as_deref()) {
        Some(true) => None,
        Some(false) => Some(Ok(wrong)),
        None => Some(Err("macOS didn't say whether an organization manages it")),
    }
}

/// Whether this is a work Mac, which goes without the job; `None` when macOS doesn't say. Asked only when something is wrong, because macOS can take 20 seconds on a busy Mac.
fn goes_without(run: launchd::Runner<'_>, config: Option<&Path>) -> Option<bool> {
    let config: Value = config
        .and_then(|at| std::fs::read(at).ok())
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    match config["fleet"]["kind"].as_str() {
        Some(kind) if !kind.is_empty() => Some(kind == "work"),
        _ => {
            let said = run("/usr/bin/profiles", &["status", "-type", "enrollment"]);
            let said = said.ok()?;
            let managed = said
                .lines()
                .find_map(|l| l.strip_prefix("MDM enrollment: "))?;
            Some(!managed.starts_with("No"))
        }
    }
}

fn check(report: &mut Value, run: launchd::Runner<'_>, at: &Places) {
    // The sense counts this Mac's push traffic only when it gets the texts of this Mac's Messages.
    let sense = &report["self_healing"]["imessage_probe"];
    let starting = sense["unproven_for_ms"].as_u64();
    let unread = if !report["imessage_health"]["apple_push"].is_null() {
        None
    } else if sense["reachable"] == false {
        Some("the iMessage sense gave no answer")
    } else if starting.is_some_and(|ms| ms < FIRST_READ_MS) {
        Some("the iMessage sense only just started")
    } else {
        return;
    };
    let wrong = match (problem(run, at), unread) {
        (None, _) => return,
        (Some(Ok(wrong)), None) => wrong,
        // `doctor --tell` would take silence for a repair.
        (Some(Ok(_)), Some(why)) | (Some(Err(why)), _) => {
            report["apple_line"] = json!({ "unread": why });
            return;
        }
    };
    let log = if wrong.ends_with("running") || wrong.ends_with("listening") {
        "; if that doesn't help, /var/log/housesitter-push-line.log says why"
    } else {
        ""
    };
    let found = Diagnostic::new(
        Severity::Warning,
        UNWATCHED,
        format!("texts to this Mac can wait up to 10 minutes when its line to Apple dies: {wrong}"),
        RepairActor::HumanRequired,
        format!(
            "run `{INSTALL}` in Terminal on this Mac; it asks for an administrator's password once{log}"
        ),
    );
    crate::doctor_fix::add_findings(report, &[found]);
}

/// Adds the finding to a doctor report when this Mac gets an agent's texts and goes without the job.
pub(crate) fn extend_doctor(report: &mut Value) {
    if cfg!(target_os = "macos") {
        check(report, &timed, &Places::here());
    }
}

/// Whether a Mac that is being given iMessage still needs [`INSTALL`].
pub(crate) fn needed() -> bool {
    cfg!(target_os = "macos") && matches!(problem(&timed, &Places::here()), Some(Ok(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    const RUNNING: &str = "system/x = {\n\tactive count = 1\n\tstate = running\n\tpid = 7\n}\n";
    const PERSONAL: &str = "Enrolled via DEP: No\nMDM enrollment: No\n";

    struct Mac {
        _dir: tempfile::TempDir,
        at: Places,
        launchd: Result<&'static str, &'static str>,
        profiles: Result<&'static str, &'static str>,
    }

    impl Mac {
        /// A personal Mac where the job works.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let at = Places {
                plist: dir.path().join("job.plist"),
                known: dir.path().join("known.json"),
                config: Some(dir.path().join("config.json")),
            };
            std::fs::write(&at.plist, "a job").unwrap();
            std::fs::write(&at.known, "{}").unwrap();
            Self {
                _dir: dir,
                at,
                launchd: Ok(RUNNING),
                profiles: Ok(PERSONAL),
            }
        }

        fn marked(self, kind: &str) -> Self {
            let config = json!({"fleet": {"kind": kind}}).to_string();
            std::fs::write(self.at.config.as_ref().unwrap(), config).unwrap();
            self
        }

        fn last_listened(&self, minutes_ago: u64) {
            let known = std::fs::File::options()
                .write(true)
                .open(&self.at.known)
                .unwrap();
            let at = SystemTime::now() - Duration::from_secs(minutes_ago * 60);
            known.set_modified(at).unwrap();
        }

        fn report(&self, health: Value) -> Value {
            let mut report = json!({"ok": true, "imessage_health": health});
            let run = |program: &str, _: &[&str]| {
                let said = match program {
                    "launchctl" => self.launchd,
                    _ => self.profiles,
                };
                said.map(String::from).map_err(String::from)
            };
            check(&mut report, &run, &self.at);
            report
        }

        fn says(&self) -> Option<String> {
            let report = self.report(json!({"ok": true, "apple_push": "receiving"}));
            let found = report["diagnostics"].as_array()?;
            assert_eq!(found.len(), 1, "{report}");
            let (says, fix) = (&found[0]["message"], found[0]["repair"].as_str().unwrap());
            let says = says.as_str().unwrap().to_string();
            assert!(fix.contains(INSTALL));
            // The job writes its log only once it has started.
            let ran = says.ends_with("running") || says.ends_with("listening");
            assert_eq!(fix.contains("push-line.log"), ran, "{says}: {fix}");
            Some(says)
        }
    }

    #[test]
    fn doctor_says_what_is_wrong_with_the_job() {
        let mac = Mac::new();
        assert_eq!(mac.says(), None);
        mac.last_listened(9);
        assert_eq!(mac.says(), None);
        mac.last_listened(11);
        assert!(mac.says().unwrap().ends_with("isn't listening"));
        std::fs::remove_file(&mac.at.known).unwrap();
        assert!(mac.says().unwrap().ends_with("isn't listening"));

        let mut mac = Mac::new();
        mac.launchd = Ok("system/x = {\n\tstate = spawn scheduled\n\t\tstate = running\n}\n");
        assert!(mac.says().unwrap().ends_with("isn't running"));
        mac.launchd = Err("failed: Could not find service \"x\" in domain for system");
        assert!(mac.says().unwrap().ends_with("isn't loaded"));
        std::fs::remove_file(&mac.at.plist).unwrap();
        assert!(mac.says().unwrap().ends_with("nothing finds a dead one"));
    }

    #[test]
    fn an_update_that_brings_the_finding_is_not_put_back() {
        let green = |report: &Value| {
            let lines = crate::doctor_report::lines(report);
            let lines: Vec<_> = lines.into_iter().map(|l| (l.area, l.ok)).collect();
            crate::auto_update::green(&lines)
        };
        let mac = Mac::new();
        let sense = |mut report: Value| {
            report["senses"] = json!([{"sense": "imessage", "ok": true, "says": "answering"}]);
            report
        };
        let health = json!({"ok": true, "apple_push": "receiving"});
        let before = green(&sense(mac.report(health.clone())));
        std::fs::remove_file(&mac.at.plist).unwrap();
        let after = sense(mac.report(health));
        assert_eq!(green(&after), before, "no line that was green is lost");
        let lines = crate::doctor_report::lines(&after);
        let red: Vec<_> = lines.iter().filter(|l| l.area == AREA).collect();
        assert_eq!(red.len(), 1, "it is said once");
        assert!(!red[0].ok);
        assert_eq!(red[0].actor.as_deref(), Some("human-required"));
    }

    /// What `doctor --tell` counts as new and as cleared, once it has told of a missing job.
    fn told_then(after: Value) -> (usize, usize) {
        let member = crate::doctor_fleet::Member::for_self("slugger", None, None, &[]);
        let read = |mut report: Value| {
            report["lanes"] = json!({"outward": {"complete": true}, "inner": {"complete": true}});
            vec![(member.clone(), crate::doctor_report::lines(&report))]
        };
        let mac = Mac::new();
        std::fs::remove_file(&mac.at.plist).unwrap();
        let first = read(mac.report(json!({"ok": true, "apple_push": "receiving"})));
        let (fresh, _) = crate::doctor_tell::news(&first, &Default::default());
        let told = fresh.iter().filter(|(_, _, l)| l.area == AREA);
        let told: std::collections::BTreeMap<_, _> =
            told.map(|(k, _, l)| (k.clone(), l.says.clone())).collect();
        assert_eq!(told.len(), 1);
        let next = read(after);
        let (fresh, cleared) = crate::doctor_tell::news(&next, &told);
        let fresh = fresh.iter().filter(|(_, _, l)| l.area == AREA).count();
        (fresh, cleared.len())
    }

    #[test]
    fn tell_says_cleared_only_once_the_job_works() {
        let receiving = json!({"ok": true, "apple_push": "receiving"});
        let mut mac = Mac::new();
        assert_eq!(told_then(mac.report(receiving.clone())), (0, 1));
        // Wrong in another way is still the same problem.
        mac.launchd = Ok("system/x = {\n\tstate = spawn scheduled\n}\n");
        assert_eq!(told_then(mac.report(receiving)), (0, 0));

        let probed = |mac: &Mac, probe: Value| {
            let mut report = json!({"ok": true, "self_healing": {"imessage_probe": probe}});
            let run = |program: &str, _: &[&str]| {
                let said = match program {
                    "launchctl" => mac.launchd,
                    _ => mac.profiles,
                };
                said.map(String::from).map_err(String::from)
            };
            check(&mut report, &run, &mac.at);
            report
        };
        let silent = json!({"probed": true, "reachable": false});
        let started = json!({"probed": true, "reachable": true, "unproven_for_ms": 5_000});
        for probe in [silent, started] {
            assert_eq!(told_then(probed(&mac, probe.clone())), (0, 0), "{probe}");
            // Nothing is said of it where the job works.
            assert_eq!(probed(&Mac::new(), probe)["apple_line"], Value::Null);
        }
        let elsewhere = json!({"probed": true, "reachable": true, "unproven_for_ms": 90_000});
        assert_eq!(probed(&mac, elsewhere)["apple_line"], Value::Null);
    }

    #[test]
    fn a_launchd_that_does_not_answer_leaves_it_to_what_the_job_wrote() {
        let mut mac = Mac::new();
        mac.launchd = Err("can't run `launchctl`: too many open files");
        assert_eq!(mac.says(), None);
        mac.last_listened(11);
        assert!(mac.says().unwrap().ends_with("isn't listening"));
    }

    #[test]
    fn a_mac_that_goes_without_the_job_hears_nothing_about_it() {
        let without = |mac: Mac| {
            std::fs::remove_file(&mac.at.plist).unwrap();
            mac.says()
        };
        assert_eq!(without(Mac::new().marked("work")), None);
        let managed = Ok("MDM enrollment: Yes (User Approved)\n");
        for profiles in [managed, Err("no answer")] {
            let mut mac = Mac::new();
            mac.profiles = profiles;
            assert_eq!(without(mac), None, "{profiles:?}");
            // What the person said about the Mac counts first.
            let mut mac = Mac::new().marked("personal");
            mac.profiles = profiles;
            assert!(without(mac).is_some(), "{profiles:?}");
        }

        // Nor is a Mac nobody can tell about called fixed.
        let mut mac = Mac::new();
        std::fs::remove_file(&mac.at.plist).unwrap();
        let health = json!({"ok": true, "apple_push": "receiving"});
        mac.profiles = Err("no answer");
        assert!(mac.report(health.clone())["apple_line"]["unread"].is_string());
        mac.profiles = managed;
        assert_eq!(mac.report(health)["apple_line"], Value::Null);

        // No iMessage here, or another Mac's Messages gets the texts.
        let mac = Mac::new();
        std::fs::remove_file(&mac.at.plist).unwrap();
        for health in [Value::Null, json!({"ok": true})] {
            let report = mac.report(health);
            assert_eq!(report["diagnostics"], Value::Null, "{report}");
        }
    }
}
