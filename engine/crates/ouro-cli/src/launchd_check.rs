//! `ouro-v2 doctor`'s launchd check (ourostack/ouroboros#2557).
//!
//! launchd starts a job from what it loaded, but a login, reboot or `bootstrap` reloads the plist
//! on disk. When the two differ, the next restart quietly starts something else. The check reads
//! this agent's own label, `bot.ouro.v2.<agent>`, and v1's `bot.ouro.daemon`, which v1's `ouro up`
//! and hourly updater write: an `ouro-v2` job there can be turned back into v1 by a reboot.

// launchd is macOS only; elsewhere the parsing and findings run only under test.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use ouro_mind::{Diagnostic, RepairActor, Severity};
use serde_json::{Value, json};
use std::path::Path;

/// The label v1's `ouro up` and updater own.
pub(crate) const V1_LABEL: &str = "bot.ouro.daemon";

/// The label an agent's `ouro-v2` daemon runs under.
pub(crate) fn label_for(agent: &str) -> String {
    format!("bot.ouro.v2.{agent}")
}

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

/// `ProgramArguments` from a plist converted to JSON (`plutil -convert json`).
pub(crate) fn plist_arguments(json_text: &str) -> Option<Vec<String>> {
    let value: Value = serde_json::from_str(json_text).ok()?;
    value["ProgramArguments"]
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// Whether `args` run `ouro-v2` for the bundle at `bundle`.
fn runs_this_agent(args: &[String], bundle: &Path) -> bool {
    let program = args.first().map(|p| Path::new(p).file_name());
    let is_v2 = program
        .flatten()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("ouro-v2"));
    let bundle_arg = args
        .iter()
        .position(|a| a == "--bundle")
        .and_then(|i| args.get(i + 1));
    is_v2 && bundle_arg.is_none_or(|b| Path::new(b.trim_end_matches('/')) == bundle)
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
            .filter(|args| runs_this_agent(args, bundle))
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
                    "Make {} start {} again, or reload the file on purpose with \
                     `launchctl bootout gui/{uid}/{} && launchctl bootstrap gui/{uid} {}`.",
                    plist.display(),
                    shell_words(loaded),
                    job.label,
                    plist.display()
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

/// The label of the job that runs `sense-<id>` for the bundle at `bundle`, from each job's
/// `(label, arguments)`: its program is `sense-<id>` and its `--sense-socket` is the bundle's.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn sense_job<'a>(
    jobs: &'a [(String, Vec<String>)],
    bundle: &Path,
    id: &str,
) -> Option<&'a str> {
    let program = format!("sense-{id}");
    let socket = bundle.join("state").join("sense.sock");
    jobs.iter()
        .find(|(_, args)| {
            args.first()
                .and_then(|p| Path::new(p).file_name())
                .is_some_and(|n| n.to_string_lossy() == program)
                && args
                    .windows(2)
                    .any(|w| w[0] == "--sense-socket" && Path::new(&w[1]) == socket)
        })
        .map(|(label, _)| label.as_str())
}

/// Restarts the launchd job that runs `sense-<id>` for `bundle` and names it.
#[cfg(target_os = "macos")]
pub(crate) fn restart_sense(bundle: &Path, id: &str) -> Result<String, String> {
    use std::process::Command;
    let home = std::env::var_os("HOME").ok_or("HOME isn't set")?;
    let jobs: Vec<(String, Vec<String>)> =
        std::fs::read_dir(Path::new(&home).join("Library/LaunchAgents"))
            .map_err(|e| format!("can't read ~/Library/LaunchAgents: {e}"))?
            .filter_map(Result::ok)
            .filter_map(|e| {
                let out = Command::new("plutil")
                    .args(["-convert", "json", "-o", "-"])
                    .arg(e.path())
                    .output()
                    .ok()?;
                let text = String::from_utf8_lossy(&out.stdout);
                let label = serde_json::from_str::<Value>(&text).ok()?["Label"]
                    .as_str()?
                    .to_string();
                Some((label, plist_arguments(&text)?))
            })
            .collect();
    let label = sense_job(&jobs, bundle, id)
        .ok_or_else(|| format!("no launchd job runs sense-{id} for this bundle"))?;
    let uid = Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| e.to_string())?;
    let target = format!(
        "gui/{}/{label}",
        String::from_utf8_lossy(&uid.stdout).trim()
    );
    let out = Command::new("launchctl")
        .args(["kickstart", "-k", &target])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(format!("restarted its launchd job {label}"))
    } else {
        Err(format!(
            "`launchctl kickstart -k {target}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// launchd is macOS only.
#[cfg(not(target_os = "macos"))]
pub(crate) fn restart_sense(_bundle: &Path, id: &str) -> Result<String, String> {
    Err(format!(
        "restarting sense-{id} needs launchd (macOS); start it again by hand"
    ))
}

/// Reads this Mac's launchd jobs for `agent` and adds what is wrong to `report`.
#[cfg(target_os = "macos")]
pub(crate) fn extend_doctor(agent: &str, bundle: &Path, report: &mut Value) {
    use std::process::Command;
    let run = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let (Some(uid), Some(home)) = (run("id", &["-u"]), std::env::var_os("HOME")) else {
        return;
    };
    let uid = uid.trim();
    let agents_dir = Path::new(&home).join("Library/LaunchAgents");
    let jobs: Vec<Job> = [label_for(agent), V1_LABEL.to_string()]
        .into_iter()
        .map(|label| {
            let plist = agents_dir.join(format!("{label}.plist"));
            let plist = plist.to_string_lossy();
            Job {
                loaded: run("launchctl", &["print", &format!("gui/{uid}/{label}")])
                    .and_then(|p| printed_arguments(&p)),
                on_disk: run("plutil", &["-convert", "json", "-o", "-", &plist])
                    .and_then(|j| plist_arguments(&j)),
                label,
            }
        })
        .collect();
    let ran = jobs.iter().any(|j| {
        j.loaded
            .as_ref()
            .is_some_and(|a| runs_this_agent(a, bundle))
    });
    let found = findings(agent, bundle, &jobs, uid, &agents_dir);
    merge(report, ran, &found);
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
    fn reads_program_arguments_from_plist_json() {
        assert_eq!(
            plist_arguments(r#"{"Label":"x","ProgramArguments":["/x/ouro-v2","up"]}"#),
            Some(vec!["/x/ouro-v2".into(), "up".into()])
        );
        assert_eq!(plist_arguments(r#"{"Label":"x","Program":"/x"}"#), None);
        assert_eq!(plist_arguments(r#"{"ProgramArguments":[1]}"#), None);
        assert_eq!(plist_arguments("not json"), None);
    }

    #[test]
    fn a_sense_job_is_found_by_its_program_and_its_bundle_socket() {
        let args = |program: &str, socket: &str| {
            vec![
                format!("/x/{program}"),
                "--sense-socket".to_string(),
                socket.to_string(),
            ]
        };
        let jobs = vec![
            (
                "other".to_string(),
                args("sense-imessage", "/b/other.ouro/state/sense.sock"),
            ),
            (
                "a2a".to_string(),
                args("sense-a2a", "/b/me.ouro/state/sense.sock"),
            ),
            (
                "mine".to_string(),
                args("sense-imessage", "/b/me.ouro/state/sense.sock"),
            ),
        ];
        let me = Path::new("/b/me.ouro");
        assert_eq!(sense_job(&jobs, me, "imessage"), Some("mine"));
        assert_eq!(sense_job(&jobs, me, "a2a"), Some("a2a"));
        assert_eq!(sense_job(&jobs, me, "teams"), None);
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
                .contains("launchctl bootout gui/501/bot.ouro.v2.slugger")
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
