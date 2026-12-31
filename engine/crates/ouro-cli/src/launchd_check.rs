//! `ouro-v2 doctor`'s launchd check (ourostack/ouroboros#2557).
//!
//! launchd starts a job from what it loaded, but a login, reboot or `bootstrap` reloads the plist
//! on disk. When the two differ, the next restart quietly starts something else. The check reads
//! this agent's own label, `bot.ouro.v2.<agent>`, and v1's `bot.ouro.daemon`, which v1's `ouro up`
//! and hourly updater write: an `ouro-v2` job there can be turned back into v1 by a reboot.
//!
//! It also finds a daemon or sense that macOS runs behind ordinary apps and builds, since then
//! people wait whenever the Mac is busy, and names the ones macOS killed as they ran.

// launchd is macOS only; elsewhere the parsing and findings run only under test.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

#[cfg(test)]
use ouro_daemon::heart::launchd::runs_this_agent;
use ouro_daemon::heart::launchd::{self, V1_LABEL, label_for};
use ouro_mind::{Diagnostic, RepairActor, Severity};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// One launchd label as it stands: what launchd runs and what its plist on disk starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Job {
    pub label: String,
    /// Program arguments of the loaded job; `None` when the label is not loaded.
    pub loaded: Option<Vec<String>>,
    /// `ProgramArguments` of the plist on disk; `None` when there is no readable file.
    pub on_disk: Option<Vec<String>>,
}

/// The program arguments in `launchctl print` output.
pub(crate) fn printed_arguments(print: &str) -> Option<Vec<String>> {
    let mut lines = print.lines().skip_while(|l| l.trim() != "arguments = {");
    lines.next()?;
    Some(
        lines
            .take_while(|l| l.trim() != "}")
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
    )
}

/// What `launchctl print` calls the way it runs a job, such as `daemon` or `interactive`.
fn spawn_type(print: &str) -> Option<&str> {
    let mut lines = print.lines();
    let named = lines.find_map(|l| l.trim().strip_prefix("spawn type = "))?;
    named.split_whitespace().next()
}

/// The code of the finding that macOS runs a job behind builds; doctor gives it its own line.
pub(crate) const BEHIND_BUILDS: &str = "launchd_behind_builds";

/// The finding for loaded jobs that run behind builds. `jobs` holds what each is to a person,
/// its plist, and its `launchctl print`.
fn behind_builds(bundle: &Path, jobs: &[(String, PathBuf, String)]) -> Option<Diagnostic> {
    let wanted = launchd::PROCESS_TYPE;
    let behind = jobs.iter().filter(|(_, _, print)| {
        spawn_type(print).is_some_and(|kind| !kind.eq_ignore_ascii_case(wanted))
    });
    let (names, plists): (Vec<_>, Vec<_>) = behind
        .map(|(name, plist, _)| (name.as_str(), format!("'{}'", plist.display())))
        .unzip();
    if names.is_empty() {
        return None;
    }
    Some(Diagnostic::new(
        Severity::Warning,
        BEHIND_BUILDS,
        format!(
            "macOS runs {} behind ordinary apps and builds, so people wait for an answer whenever this Mac is busy: launchd did not start them with ProcessType {wanted}.",
            names.join(", ")
        ),
        RepairActor::AgentRunnable,
        format!(
            "Run `for p in {}; do plutil -replace ProcessType -string {wanted} \"$p\"; done`, then {}, which cuts running turns off and goes on with them after.",
            plists.join(" "),
            launchd::restart_command(bundle)
        ),
    ))
}

/// Doctor's line for programs macOS killed as they started.
pub(crate) const MACOS_KILLS: &str = "macos_kills";

/// Where macOS keeps crash reports, and the folder in it that it moves older ones to.
const CRASH_REPORTS: &str = "Library/Logs/DiagnosticReports";

/// When this Mac started, in seconds since 1970, from `sysctl -n kern.boottime`.
fn booted(sysctl: &str) -> Option<i64> {
    let sec = sysctl.split("sec = ").nth(1)?;
    sec.split(',').next()?.trim().parse().ok()
}

/// A program macOS killed over its code signature.
struct Kill {
    name: String,
    at: jiff::Timestamp,
    /// `at` as the Mac's own clock showed it.
    clock: String,
}

/// The kill in a crash report, when macOS refused to let a program that one of the launchd jobs
/// in `labels` started run at all. Other signature kills, such as of a damaged file, don't
/// heal themselves, so they are left out.
fn launch_kill(labels: &[String], report: &str) -> Option<Kill> {
    // The first line sums the report up, and the rest is a second JSON value.
    let report: Value = serde_json::from_str(report.split_once('\n')?.1).ok()?;
    let why = &report["termination"];
    let job = report["coalitionName"].as_str()?;
    if why["namespace"] != "CODESIGNING"
        || why["indicator"] != "Launch Constraint Violation"
        || !labels.iter().any(|label| {
            let rest = job.strip_prefix(label.as_str());
            // The job that restarts a daemon runs the same program, to check that it starts.
            rest.is_some_and(|rest| {
                let old = rest.strip_prefix(".restart.");
                rest.is_empty() || old.is_some_and(|old| old.parse::<u64>().is_ok())
            })
        })
    {
        return None;
    }
    let time = report["captureTime"].as_str()?;
    let at = jiff::fmt::strtime::parse("%Y-%m-%d %H:%M:%S%.f %z", time).ok()?;
    Some(Kill {
        name: report["procName"].as_str()?.to_string(),
        at: at.to_timestamp().ok()?,
        clock: time.get(..16)?.to_string(),
    })
}

/// What doctor says of the programs of an agent's jobs, `labels`, that macOS killed over their
/// signature since `since`, from the crash reports in `dirs`. macOS did that at the first start
/// after an update of macOS, and launchd started them again (ourostack/ouroboros#4090).
fn killed_by_macos(
    bundle: &Path,
    labels: &[String],
    dirs: &[PathBuf],
    since: i64,
) -> Option<String> {
    // The main program may be installed as `ouro` too.
    let ours: Vec<&str> = ouro_core::build::release_binaries()
        .chain(["ouro"])
        .collect();
    let files = dirs.iter().filter_map(|d| std::fs::read_dir(d).ok());
    let mut kills: Vec<_> = files
        .flatten()
        .flatten()
        .filter(|f| {
            let name = f.file_name();
            let name = name.to_string_lossy();
            name.ends_with(".ips") && ours.iter().any(|b| name.starts_with(&format!("{b}-")))
        })
        .filter_map(|f| launch_kill(labels, &std::fs::read_to_string(f.path()).ok()?))
        .filter(|kill| kill.at.as_second() >= since)
        .collect();
    kills.sort_by_key(|kill| kill.at);
    let last = &kills.last()?.clock;
    let mut names: Vec<&str> = kills.iter().map(|kill| kill.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let times = match kills.len() {
        1 => "once".to_string(),
        n => format!("{n} times"),
    };
    Some(format!(
        "macOS's code-signing check killed {} since this Mac started ({times}, last at {last}). launchd starts a killed program again; if one is still down, run {}",
        names.join(", "),
        launchd::restart_command(bundle)
    ))
}

fn shell_words(args: &[String]) -> String {
    format!("`{}`", args.join(" "))
}

/// What the doctor finds wrong with `jobs` for this agent. `uid` and `agents_dir` (the
/// LaunchAgents folder) only shape the repair text.
pub(crate) fn findings(
    agent: &str,
    bundle: &Path,
    jobs: &[Job],
    uid: &str,
    agents_dir: &Path,
) -> Vec<Diagnostic> {
    let own = label_for(agent);
    let own_plist = agents_dir.join(format!("{own}.plist"));
    let mut out = Vec::new();
    for job in jobs {
        let Some(loaded) = job
            .loaded
            .as_ref()
            .filter(|args| launchd::plist_runs_agent(&job.label, args, bundle))
        else {
            continue;
        };
        let plist = agents_dir.join(format!("{}.plist", job.label));
        let drift = match &job.on_disk {
            Some(disk) if disk == loaded => None,
            Some(disk) => Some(format!(
                "its plist on disk ({}) starts {} instead, so the next login or reboot starts that",
                plist.display(),
                shell_words(disk)
            )),
            None => Some(format!(
                "no plist is on disk at {}, so the job is gone after the next login or reboot",
                plist.display()
            )),
        };
        if job.label == V1_LABEL {
            let why = drift.unwrap_or_else(|| {
                "v1's `ouro up` and hourly updater write that plist, so they can turn it back into v1"
                    .to_string()
            });
            out.push(Diagnostic::new(
                Severity::Error,
                "launchd_shared_label",
                format!("launchd runs this agent under {V1_LABEL}, v1's label; {why}."),
                RepairActor::AgentRunnable,
                format!(
                    "Move it to its own label: write {} with Label {own} and ProgramArguments {}, \
                     then `launchctl bootout gui/{uid}/{V1_LABEL} && launchctl bootstrap gui/{uid} {}`, \
                     and delete {} unless this Mac also runs v1's daemon.",
                    own_plist.display(),
                    shell_words(loaded),
                    own_plist.display(),
                    plist.display()
                ),
            ));
        } else if let Some(why) = drift {
            out.push(Diagnostic::new(
                Severity::Error,
                "launchd_plist_drift",
                format!(
                    "launchd runs {} under {}, but {why}.",
                    shell_words(loaded),
                    job.label
                ),
                RepairActor::AgentRunnable,
                format!(
                    "Make {} start {} again, or reload the file on purpose with {}.",
                    plist.display(),
                    shell_words(loaded),
                    launchd::restart_command(bundle)
                ),
            ));
        }
    }
    out
}

/// Adds the `launchd_job` check and its findings to a doctor report, when launchd runs this agent.
pub(crate) fn merge(report: &mut Value, ran: bool, found: &[Diagnostic]) {
    if !ran {
        return;
    }
    crate::doctor_fix::add_findings(report, found);
    let Some(obj) = report.as_object_mut() else {
        return;
    };
    let ok = found.is_empty();
    if let Some(checks) = obj
        .entry("checks")
        .or_insert_with(|| json!([]))
        .as_array_mut()
    {
        checks.push(json!({"check": "launchd_job", "ok": ok}));
    }
    if !ok {
        obj.insert("ok".into(), json!(false));
    }
}

/// Reads this Mac's launchd jobs for `agent` and adds what is wrong to `report`.
#[cfg(target_os = "macos")]
pub(crate) fn extend_doctor(agent: &str, bundle: &Path, report: &mut Value) {
    check_jobs(agent, bundle, report, &launchd::system);
}

fn check_jobs(agent: &str, bundle: &Path, report: &mut Value, runner: launchd::Runner<'_>) {
    check_jobs_in(agent, bundle, report, runner, &launchd::agents_dir());
}

fn check_jobs_in(
    agent: &str,
    bundle: &Path,
    report: &mut Value,
    runner: launchd::Runner<'_>,
    agents_dir: &Path,
) {
    let run = |program: &str, args: &[&str]| runner(program, args).ok();
    let Some(uid) = run("id", &["-u"]) else {
        return;
    };
    let uid = uid.trim();
    let jobs: Vec<Job> = [label_for(agent), V1_LABEL.to_string()]
        .into_iter()
        .map(|label| {
            let plist = agents_dir.join(format!("{label}.plist"));
            let plist = plist.to_string_lossy();
            Job {
                loaded: run("launchctl", &["print", &format!("gui/{uid}/{label}")])
                    .and_then(|p| printed_arguments(&p)),
                on_disk: run("plutil", &["-convert", "json", "-o", "-", &plist])
                    .and_then(|j| launchd::plist_arguments(&j)),
                label,
            }
        })
        .collect();
    let ran = jobs.iter().any(|j| {
        j.loaded
            .as_ref()
            .is_some_and(|a| launchd::plist_runs_agent(&j.label, a, bundle))
    });
    if !ran
        && jobs.iter().any(|job| {
            job.on_disk
                .as_ref()
                .is_some_and(|args| launchd::plist_runs_agent(&job.label, args, bundle))
        })
        && let Err(why) = launchd::check_gui(runner, &format!("gui/{uid}"))
    {
        let code = match why {
            launchd::GuiError::NoLogin(..) => "launchd_gui_missing",
            launchd::GuiError::CheckFailed(..) => "launchd_gui_check_failed",
        };
        let warning = Diagnostic::new(
            Severity::Warning,
            code,
            format!("Can't confirm this agent's LaunchAgent is loaded: {why}"),
            RepairActor::AgentRunnable,
            format!("Check `launchctl print gui/{uid}` before relying on a graphical session."),
        );
        crate::doctor_fix::add_findings(report, &[warning]);
    }
    merge(
        report,
        ran,
        &findings(agent, bundle, &jobs, uid, agents_dir),
    );
    let print = |label: &str| run("launchctl", &["print", &format!("gui/{uid}/{label}")]);
    let daemon = jobs.iter().filter(|j| {
        let loaded = j.loaded.as_ref();
        loaded.is_some_and(|args| launchd::plist_runs_agent(&j.label, args, bundle))
    });
    let mut running: Vec<_> = daemon
        .map(|j| {
            (
                "the daemon".to_string(),
                j.label.clone(),
                agents_dir.join(format!("{}.plist", j.label)),
            )
        })
        .collect();
    let senses = launchd::senses(runner, agents_dir, bundle);
    running.extend(
        senses
            .into_iter()
            .map(|(id, s)| (format!("sense-{id}"), s.label, s.plist)),
    );
    let mut labels = vec![label_for(agent)];
    labels.extend(running.iter().map(|(_, label, _)| label.clone()));
    let booted = run("/usr/sbin/sysctl", &["-n", "kern.boottime"]).and_then(|b| booted(&b));
    if let (Some(booted), Some(home)) = (booted, crate::user_home_dir()) {
        let reports = home.join(CRASH_REPORTS);
        let dirs = [reports.join("Retired"), reports];
        report[MACOS_KILLS] = json!(killed_by_macos(bundle, &labels, &dirs, booted));
    }
    let running: Vec<_> = running
        .into_iter()
        .filter_map(|(name, label, plist)| Some((name, plist, print(&label)?)))
        .collect();
    // Not part of the `launchd_job` check: an update that turns that red is put back, and going
    // back to the old build wouldn't change how macOS runs the job.
    if let Some(behind) = behind_builds(bundle, &running) {
        crate::doctor_fix::add_findings(report, &[behind]);
    }
}

/// launchd is macOS only.
#[cfg(not(target_os = "macos"))]
pub(crate) fn extend_doctor(_agent: &str, _bundle: &Path, _report: &mut Value) {}

#[cfg(test)]
mod tests {
    use super::*;

    const BUNDLE: &str = "/Users/someone/AgentBundles/slugger.ouro";
    const V2: &str = "/Users/someone/.local/bin/ouro-v2";

    fn v2_args() -> Vec<String> {
        [
            V2,
            "up",
            "--foreground",
            "--bundle",
            BUNDLE,
            "--addr",
            "127.0.0.1:18795",
        ]
        .map(String::from)
        .to_vec()
    }

    fn v1_args() -> Vec<String> {
        [
            "/opt/homebrew/bin/node",
            "/Users/someone/.ouro-cli/CurrentVersion/node_modules/@ouro.bot/cli/dist/heart/daemon/daemon-entry.js",
            "--socket",
            "/tmp/ouroboros-daemon.sock",
        ]
        .map(String::from)
        .to_vec()
    }

    fn job(label: &str, loaded: Option<Vec<String>>, on_disk: Option<Vec<String>>) -> Job {
        Job {
            label: label.to_string(),
            loaded,
            on_disk,
        }
    }

    fn check(jobs: &[Job]) -> Vec<Diagnostic> {
        findings(
            "slugger",
            Path::new(BUNDLE),
            jobs,
            "501",
            Path::new("/Users/someone/Library/LaunchAgents"),
        )
    }

    #[test]
    fn reads_arguments_from_launchctl_print() {
        let print = "gui/501/bot.ouro.daemon = {\n\tactive count = 1\n\tprogram = /x/ouro-v2\n\targuments = {\n\t\t/x/ouro-v2\n\t\tup\n\t\t--foreground\n\t}\n\n\tstdout path = /x/log\n}\n";
        assert_eq!(
            printed_arguments(print),
            Some(vec![
                "/x/ouro-v2".into(),
                "up".into(),
                "--foreground".into()
            ])
        );
        assert_eq!(
            printed_arguments("gui/501/x = {\n\tprogram = /x\n}\n"),
            None
        );
    }

    #[test]
    fn doctor_checks_either_native_name_and_ignores_other_programs_and_agents() {
        let dir = tempfile::tempdir().unwrap();
        for (program, root, verb, checked) in [
            ("/x/ouro", BUNDLE, "up", true),
            ("/x/ouro-v2", BUNDLE, "up", true),
            ("/x/ouro", "/b/other.ouro", "up", false),
            ("/x/ouro-v2-helper", BUNDLE, "up", false),
            ("/bin/node", BUNDLE, "up", false),
            ("/bin/sh", BUNDLE, "up", false),
            ("/x/ouro", BUNDLE, "status", false),
        ] {
            let args = [program, verb, "--foreground", "--bundle", root];
            let run = |program: &str, asked: &[&str]| match (program, asked) {
                ("id", ["-u"]) => Ok("501".into()),
                ("launchctl", ["print", "gui/501/bot.ouro.v2.slugger"]) => Ok(format!(
                    "arguments = {{\n{}\n}}\nspawn type = interactive\n",
                    args.join("\n")
                )),
                ("plutil", [.., path]) if path.ends_with("bot.ouro.v2.slugger.plist") => {
                    Ok(json!({"ProgramArguments": args}).to_string())
                }
                _ => Err("no synthetic job".into()),
            };
            let mut report = json!({"ok": true, "diagnostics": []});
            check_jobs_in("slugger", Path::new(BUNDLE), &mut report, &run, dir.path());
            assert_eq!(
                report["checks"]
                    .as_array()
                    .is_some_and(|checks| checks.iter().any(|c| c["check"] == "launchd_job")),
                checked,
                "{args:?}: {report}"
            );
            assert_eq!(report["ok"], true, "{report}");
        }
    }

    #[test]
    fn reads_program_arguments_from_plist_json() {
        assert_eq!(
            launchd::plist_arguments(r#"{"Label":"x","ProgramArguments":["/x/ouro-v2","up"]}"#),
            Some(vec!["/x/ouro-v2".into(), "up".into()])
        );
        assert_eq!(
            launchd::plist_arguments(r#"{"Label":"x","Program":"/x"}"#),
            None
        );
        assert_eq!(
            launchd::plist_arguments(r#"{"ProgramArguments":[1]}"#),
            None
        );
        assert_eq!(launchd::plist_arguments("not json"), None);
    }

    #[test]
    fn names_the_jobs_macos_runs_behind_builds_and_how_to_put_them_first() {
        let job = |name: &str, kind: &str| {
            let print = format!("gui/501/x = {{\n\tpid = 7\n\tspawn type = {kind}\n}}\n");
            (
                name.to_string(),
                PathBuf::from(format!("/A b/{name}.plist")),
                print,
            )
        };
        let check = |jobs: &[_]| behind_builds(Path::new(BUNDLE), jobs);
        let first = job("sense-mail", "interactive (4)");
        assert_eq!(check(std::slice::from_ref(&first)), None);
        let untold = ("x".to_string(), PathBuf::new(), "no such line".to_string());
        assert_eq!(check(&[untold]), None);

        let found = check(&[
            job("the daemon", "daemon (3)"),
            first,
            job("sense-a2a", "adaptive (6)"),
        ]);
        let found = found.unwrap();
        assert_eq!(found.code, "launchd_behind_builds");
        assert_eq!(found.severity, Severity::Warning);
        assert!(
            found.message.contains("runs the daemon, sense-a2a behind"),
            "{}",
            found.message
        );
        assert!(
            found.repair.contains(
                "`for p in '/A b/the daemon.plist' '/A b/sense-a2a.plist'; do plutil -replace ProcessType -string Interactive \"$p\"; done`, then `ouro-v2 restart --agent slugger`"
            ),
            "{}",
            found.repair
        );
    }

    #[test]
    fn names_what_macos_killed_as_it_started_since_the_mac_started() {
        let dir = tempfile::tempdir().unwrap();
        let retired = dir.path().join("Retired");
        std::fs::create_dir(&retired).unwrap();
        // The fields macOS wrote for the kills of 23 December 2026.
        let kill = |name: &str, job: &str, at: &str| {
            json!({"procName": name, "coalitionName": job, "captureTime": at,
                "termination": {"flags": 66, "code": 4, "namespace": "CODESIGNING",
                    "indicator": "Launch Constraint Violation"}})
        };
        let write = |file: PathBuf, body: &Value| {
            std::fs::write(file, format!("{}\n{body:#}", json!({"bug_type": "309"}))).unwrap();
        };
        let (job, teams_job) = ("bot.ouro.v2.ada", "bot.ouro.sense-teams");
        let labels = [job.to_string(), teams_job.to_string()];
        let daemon = "2026-12-23 10:20:48.3495 -0800";
        let teams = "2026-12-23 10:20:46.9947 -0800";
        let boot = "{ sec = 1798049880, usec = 0 } Wed Dec 23 10:18:00 2026\n";
        let since = booted(boot).unwrap();
        let dirs = [retired.clone(), dir.path().to_path_buf()];
        let says = || killed_by_macos(Path::new("/a/ada.ouro"), &labels, &dirs, since);

        let early = kill("ouro-v2", job, "2026-12-21 15:10:23.8463 -0800");
        write(retired.join("ouro-v2-early.ips"), &early);
        assert_eq!(says(), None, "before the restart");

        let mut others = vec![
            kill("ouro-v2", "bot.ouro.v2.adam", daemon),
            kill("ouro-v2", "bot.ouro.v2.ada.restart.bob", daemon),
            kill("ouro-v2", "com.openssh.sshd.1", daemon),
        ];
        let mut damaged = kill("ouro-v2", job, daemon);
        damaged["termination"]["indicator"] = json!("Invalid Page");
        others.push(damaged);
        for (n, other) in others.iter().enumerate() {
            write(dir.path().join(format!("ouro-v2-{n}.ips")), other);
        }
        std::fs::write(dir.path().join("sense-ahp-1.ips"), "cut short").unwrap();
        assert_eq!(says(), None, "none is such a kill of this agent's");

        let moved = retired.join("sense-teams-1.ips");
        write(moved, &kill("sense-teams", teams_job, teams));
        let here = dir.path().join("ouro-v2-now.ips");
        write(here, &kill("ouro-v2", job, daemon));
        let job = "bot.ouro.v2.ada.restart.7";
        write(
            dir.path().join("ouro-restart.ips"),
            &kill("ouro", job, teams),
        );
        let says = says().unwrap();
        assert!(
            says.contains("killed ouro, ouro-v2, sense-teams since"),
            "{says}"
        );
        assert!(
            says.contains("(3 times, last at 2026-12-23 10:20)"),
            "{says}"
        );
        assert!(says.contains("`ouro-v2 restart --agent ada`"), "{says}");
    }

    #[test]
    fn doctor_explains_an_unavailable_desktop_only_for_a_configured_launch_agent() {
        let report = |configured: bool, desktop: Result<String, String>| {
            let mut report = json!({"ok": true, "diagnostics": []});
            let run = |program: &str, args: &[&str]| match (program, args) {
                ("id", ["-u"]) => Ok("501\n".into()),
                ("plutil", [.., path])
                    if configured && path.ends_with("bot.ouro.v2.slugger.plist") =>
                {
                    Ok(json!({"ProgramArguments": v2_args()}).to_string())
                }
                ("plutil", _) => Err("no plist".into()),
                ("launchctl", ["print", "gui/501"]) => {
                    assert!(configured, "do not require a desktop for a headless daemon");
                    desktop.clone()
                }
                ("launchctl", ["print", _]) => Err("service not loaded".into()),
                ("/usr/sbin/sysctl", _) => Err("no start time".into()),
                _ => unreachable!(),
            };
            check_jobs("slugger", Path::new(BUNDLE), &mut report, &run);
            report
        };
        let missing = report(true, Err("Could not find domain for user gui: 501".into()));
        assert_eq!(missing["ok"], true);
        assert_eq!(missing["diagnostics"][0]["code"], "launchd_gui_missing");
        let denied = report(true, Err("Operation not permitted".into()));
        assert_eq!(denied["diagnostics"][0]["code"], "launchd_gui_check_failed");
        assert_eq!(report(true, Ok(String::new()))["diagnostics"], json!([]));
        assert_eq!(
            report(false, Err("Could not find domain for user gui: 501".into()))["diagnostics"],
            json!([])
        );
    }

    #[test]
    fn the_agent_label_is_its_own() {
        assert_eq!(label_for("slugger"), "bot.ouro.v2.slugger");
    }

    #[test]
    fn flags_v2_under_v1_label_whose_plist_was_rewritten_for_v1() {
        // What #2557 saw: launchd runs ouro-v2, the file on disk now starts v1's Node daemon.
        let found = check(&[job(V1_LABEL, Some(v2_args()), Some(v1_args()))]);
        assert_eq!(found.len(), 1);
        let d = &found[0];
        assert_eq!(d.code, "launchd_shared_label");
        assert_eq!(d.severity, Severity::Error);
        assert_eq!(d.actor, RepairActor::AgentRunnable);
        assert!(d.message.contains("v1's label"), "{}", d.message);
        assert!(d.message.contains("daemon-entry.js"), "{}", d.message);
        assert!(d.message.contains("next login or reboot"), "{}", d.message);
        assert!(
            d.repair.contains(
                &Path::new("/Users/someone/Library/LaunchAgents")
                    .join("bot.ouro.v2.slugger.plist")
                    .display()
                    .to_string()
            ),
            "{}",
            d.repair
        );
        assert!(
            d.repair.contains("Label bot.ouro.v2.slugger"),
            "{}",
            d.repair
        );
        assert!(
            d.repair.contains(&format!("`{}`", v2_args().join(" "))),
            "{}",
            d.repair
        );
        assert!(
            d.repair.contains(
                "launchctl bootout gui/501/bot.ouro.daemon && launchctl bootstrap gui/501"
            ),
            "{}",
            d.repair
        );
    }

    #[test]
    fn flags_v2_under_v1_label_even_while_the_file_still_matches() {
        let found = check(&[job(V1_LABEL, Some(v2_args()), Some(v2_args()))]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].code, "launchd_shared_label");
        assert!(
            found[0].message.contains("can turn it back into v1"),
            "{}",
            found[0].message
        );
    }

    #[test]
    fn flags_own_label_drift_and_a_missing_file() {
        let drifted = check(&[job("bot.ouro.v2.slugger", Some(v2_args()), Some(v1_args()))]);
        assert_eq!(drifted.len(), 1);
        assert_eq!(drifted[0].code, "launchd_plist_drift");
        assert_eq!(drifted[0].severity, Severity::Error);
        assert!(
            drifted[0].message.contains("under bot.ouro.v2.slugger"),
            "{}",
            drifted[0].message
        );
        assert!(
            drifted[0]
                .repair
                .contains("`ouro-v2 restart --agent slugger`")
        );

        let missing = check(&[job("bot.ouro.v2.slugger", Some(v2_args()), None)]);
        assert_eq!(missing.len(), 1);
        assert!(
            missing[0].message.contains("no plist is on disk"),
            "{}",
            missing[0].message
        );
    }

    #[test]
    fn a_matching_own_label_and_other_jobs_are_fine() {
        let other_bundle: Vec<String> = [V2, "up", "--bundle", "/elsewhere/other.ouro"]
            .map(String::from)
            .to_vec();
        assert!(
            check(&[
                job("bot.ouro.v2.slugger", Some(v2_args()), Some(v2_args())),
                job(V1_LABEL, Some(v1_args()), Some(v1_args())),
                job(V1_LABEL, Some(other_bundle), None),
                job("bot.ouro.v2.slugger", None, Some(v1_args())),
            ])
            .is_empty()
        );
    }

    #[test]
    fn a_job_without_bundle_and_a_trailing_slash_count_as_this_agent() {
        let no_bundle: Vec<String> = [V2, "up", "--foreground"].map(String::from).to_vec();
        assert!(runs_this_agent(&no_bundle, Path::new(BUNDLE)));
        let slash: Vec<String> = [V2, "up", "--bundle", &format!("{BUNDLE}/")]
            .map(String::from)
            .to_vec();
        assert!(runs_this_agent(&slash, Path::new(BUNDLE)));
        assert!(!runs_this_agent(&[], Path::new(BUNDLE)));
    }

    #[test]
    fn merge_adds_the_check_and_fails_the_report_only_on_findings() {
        let mut quiet = json!({"ok": true, "checks": [], "diagnostics": []});
        merge(&mut quiet, false, &[]);
        assert_eq!(quiet, json!({"ok": true, "checks": [], "diagnostics": []}));

        let mut clean = json!({"ok": true, "checks": [], "diagnostics": []});
        merge(&mut clean, true, &[]);
        assert_eq!(clean["ok"], json!(true));
        assert_eq!(
            clean["checks"][0],
            json!({"check": "launchd_job", "ok": true})
        );

        let mut broken = json!({"ok": true, "diagnostics": []});
        let found = check(&[job(V1_LABEL, Some(v2_args()), Some(v1_args()))]);
        merge(&mut broken, true, &found);
        assert_eq!(broken["ok"], json!(false));
        assert_eq!(
            broken["checks"][0],
            json!({"check": "launchd_job", "ok": false})
        );
        assert_eq!(
            broken["diagnostics"][0]["code"],
            json!("launchd_shared_label")
        );
        assert_eq!(broken["summary"]["error"], json!(1));
    }
}
