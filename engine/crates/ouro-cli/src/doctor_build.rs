//! Doctor's `build` line: which commit each running binary was built from (this `ouro-v2`, the
//! daemon, each connected sense), and under `--probe` whether that is on main. Lanes install
//! their own builds over each other; this line says what a machine actually runs.

use serde_json::{Value, json};
use std::process::Command;

/// Asks GitHub through `gh api <path> --jq <jq>`.
pub(crate) type Github<'a> = &'a dyn Fn(&str, &str) -> Result<String, String>;

const REPO: &str = crate::updater::DEFAULT_REPO;

/// Runs `gh api`; tries `PATH` first, then Homebrew's places, since an ssh or launchd run may not
/// have Homebrew on its `PATH`.
pub(crate) fn gh_api(path: &str, jq: &str) -> Result<String, String> {
    let mut missing = String::new();
    for gh in ["gh", "/opt/homebrew/bin/gh", "/usr/local/bin/gh"] {
        match Command::new(gh).args(["api", path, "--jq", jq]).output() {
            Ok(o) if o.status.success() => {
                return Ok(String::from_utf8_lossy(&o.stdout).trim().to_string());
            }
            Ok(o) => return Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
            Err(e) => missing = e.to_string(),
        }
    }
    Err(format!("couldn't run `gh`: {missing}"))
}

/// Each running binary and its commit: this `ouro-v2`, the daemon (from its `/v1/health`) and
/// each connected sense (from its heartbeat, in `/v1/senses`). `unknown` for a binary built
/// before builds carried their commit.
pub(crate) fn running(health: Option<&Value>, senses: Option<&Value>) -> Vec<(String, String)> {
    let mut out = vec![(
        "ouro-v2".to_string(),
        ouro_core::build::commit().to_string(),
    )];
    if let Some(h) = health {
        out.push(("daemon".into(), commit_of(&h["engine"]["commit"])));
    }
    let empty = Vec::new();
    let senses = senses
        .and_then(|v| v["senses"].as_array())
        .unwrap_or(&empty);
    for s in senses.iter().filter(|s| s["connected"] == json!(true)) {
        let id = s["id"].as_str().unwrap_or("?");
        out.push((format!("sense-{id}"), commit_of(&s["health"]["commit"])));
    }
    out
}

fn commit_of(v: &Value) -> String {
    v.as_str()
        .filter(|c| !c.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

fn short(commit: &str) -> &str {
    commit.get(..9).unwrap_or(commit)
}

const RELEASE_REPAIR: &str = "run `ouro-v2 update --check --json`, install data.latest_version with `ouro-v2 update --version <tag> --install-dir <daemon directory>`, which restarts the daemon and senses";
const SOURCE_REPAIR: &str = "from `engine/` in a clean checkout of the latest origin/main, run `cargo run --locked --bin ouro-v2 -- update --from-main --install-dir <daemon directory>`, which restarts the daemon and senses";

fn release(build: &Value) -> Option<crate::updater::ParsedVersion> {
    build["version"]
        .as_str()
        .filter(|v| v.starts_with("v2-"))
        .and_then(crate::updater::parse_version)
}

fn sense_issues(status: &Value, running: &[(String, String)], says: &mut String) -> Vec<Value> {
    let daemon = &status["engine"];
    let mut issues = Vec::new();
    let mut add = |name: &str, source: &str, commit: Option<&str>, problem: &str| {
        let detail = match problem {
            "missing" => "is missing",
            "unverified" => "has no verifiable build record",
            "older" => "is older than the daemon",
            _ => "differs from the daemon",
        };
        says.push_str(&format!("; {source} {name} {detail}"));
        issues.push(json!({"binary":name, "source":source, "commit":commit, "problem":problem}));
    };
    for name in ouro_core::build::release_binaries().filter(|b| b.starts_with("sense-")) {
        let file = &status["installed_senses"][name];
        let commit = file["commit"].as_str();
        let older = file["older"] == true
            || release(file)
                .zip(release(daemon))
                .is_some_and(|(s, d)| s < d);
        if let Some(problem) = file["problem"].as_str() {
            add(name, "installed", None, problem);
        } else if older {
            add(name, "installed", commit, "older");
        } else if commit.is_some()
            && file["commit"] != daemon["commit"]
            && file["commit"] != status["installed_engine"]["commit"]
        {
            add(name, "installed", commit, "different");
        }
        if let Some((_, live)) = running.iter().find(|(bin, _)| bin == name)
            && live != "unknown"
            && daemon["commit"].is_string()
            && daemon["commit"] != live.as_str()
        {
            let problem = if older && commit == Some(live.as_str()) {
                "older"
            } else {
                "different"
            };
            add(name, "running", Some(live), problem);
        }
    }
    issues
}

/// What still runs another build than `commit`, the one now where the daemon starts: the daemon
/// itself and any connected sense. Empty when the daemon starts from somewhere else.
pub(crate) fn behind(status: &Value, senses: Option<&Value>, commit: &str) -> Vec<String> {
    if status["installed_engine"]["commit"] != commit {
        return Vec::new();
    }
    let ships = |bin: &str| ouro_core::build::release_binaries().any(|b| b == bin);
    running(Some(status), senses)
        .into_iter()
        .skip(1) // This CLI, which runs nothing for the agent.
        .filter(|(bin, live)| bin == "daemon" || (ships(bin) && live != "unknown"))
        .filter(|(_, live)| live != commit)
        .map(|(bin, _)| bin)
        .collect()
}

/// Extend the existing running-build verdict with evidence from the daemon's launch path.
/// An unrelated invoking CLI is never evidence that the daemon needs a restart.
pub(crate) fn report(
    status: Option<&Value>,
    senses: Option<&Value>,
    github: Option<Github>,
) -> Value {
    let running = running(status, senses);
    let mut out = verdict(&running, github);
    let Some(status) = status else { return out };
    let daemon = &status["engine"];
    let installed = &status["installed_engine"];
    let unverified = !installed.is_object() || status["installed_build_unknown"] == true;
    let missing = status["missing_commits"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    out["installed"] = installed.clone();
    out["installed_verified"] = json!(!unverified);
    out["missing_commits"] = json!(missing);
    out["daemon_on_main_at_build"] = daemon["on_main"].clone();
    let mut says = out["says"].as_str().unwrap_or_default().to_owned();
    if let Some(on_main) = daemon["on_main"].as_bool() {
        says.push_str(if on_main {
            "; daemon commit on main at build"
        } else {
            "; daemon commit not on main at build"
        });
    }
    if installed.is_object() && installed["commit"] != daemon["commit"] {
        says.push_str(&format!(
            "; installed {}",
            short(&commit_of(&installed["commit"]))
        ));
    }
    let order = release(daemon)
        .zip(release(installed))
        .map(|(a, b)| a.cmp(&b));
    let behind = missing.contains(&installed["commit"]) || order == Some(std::cmp::Ordering::Less);
    let unknown = unverified
        || (installed.is_object()
            && !behind
            && order != Some(std::cmp::Ordering::Greater)
            && status["installed_commit_in_daemon"] != true
            && (installed["commit"] != daemon["commit"]
                || installed["version"] != daemon["version"]));
    if !missing.is_empty() {
        let commits = missing
            .iter()
            .take(4)
            .filter_map(Value::as_str)
            .map(short)
            .collect::<Vec<_>>()
            .join(", ");
        says.push_str(&format!("; daemon lacks {commits}"));
        if missing.len() > 4 {
            says.push_str(" and more (`ouro-v2 doctor --json` lists the known commits)");
        }
    } else if behind {
        says.push_str("; daemon is behind the installed release");
    }
    if unverified {
        says.push_str(if status["installed_build_unknown"] == true {
            "; installed build unverified: the launch file is missing or unreadable"
        } else {
            "; installed build unverified: the daemon didn't report it"
        });
    } else if unknown {
        says.push_str("; can't tell which build is newer");
    }
    let issues = sense_issues(status, &running, &mut says);
    out["sense_issues"] = json!(issues);
    out["says"] = json!(says);
    let off_main = daemon["on_main"] == false && !out["main"].is_string();
    if out["ok"] == true && (behind || unknown || off_main || !issues.is_empty()) {
        out["ok"] = json!(false);
        out["actor"] = json!("agent-runnable");
        out["fix"] = json!(
            if unknown && !off_main && !unverified && installed["commit"].is_string() {
                "compare the commits in a full checkout before restarting: `git log --oneline <running>...<installed>`"
            } else if issues.iter().any(|issue| issue["source"] == "installed") {
                if release(daemon).is_some() {
                    RELEASE_REPAIR
                } else {
                    SOURCE_REPAIR
                }
            } else if unverified || off_main || installed["on_main"] == false {
                RELEASE_REPAIR
            } else if !issues.is_empty() {
                "run `ouro-v2 restart --agent <agent>`, which restarts the daemon and senses on the installed build, then `ouro-v2 doctor`"
            } else {
                "run `ouro-v2 restart --agent <agent>`, which restarts the daemon on the installed build, then `ouro-v2 doctor`"
            }
        );
    }
    out
}

/// `a`, `a and b`, `a, b and c`, and whether that is one thing.
fn names(bins: &[String]) -> (String, bool) {
    let text = match bins {
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        [] => String::new(),
    };
    (text, bins.len() == 1)
}

/// The `build` entry of the report. Without `github` it lists the commits; with it, each commit
/// is compared with main and the newest v2 release: red when one is neither on main nor contains
/// that release, or doesn't say its commit.
pub(crate) fn verdict(running: &[(String, String)], github: Option<Github>) -> Value {
    let mut groups: Vec<(&str, Vec<String>)> = Vec::new();
    for (bin, commit) in running {
        match groups.iter_mut().find(|g| g.0 == commit) {
            Some(g) => g.1.push(bin.clone()),
            None => groups.push((commit, vec![bin.clone()])),
        }
    }
    let listed = json!(
        running
            .iter()
            .map(|(b, c)| json!({"binary": b, "commit": c}))
            .collect::<Vec<_>>()
    );
    let plain = || {
        groups
            .iter()
            .map(|(c, bins)| {
                let (who, one) = names(bins);
                format!("{who} {} {}", if one { "runs" } else { "run" }, short(c))
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    let Some(gh) = github else {
        return json!({"ok": true, "says": format!("{} (`ouro-v2 doctor --probe` compares them with main)", plain()), "running": listed});
    };
    let main = gh(&format!("repos/{REPO}/commits/main"), ".sha");
    let tag = gh(
        &format!("repos/{REPO}/releases?per_page=30"),
        r#"[.[] | select(.tag_name | startswith("v2-"))][0].tag_name"#,
    );
    let (main, tag) = match (main, tag) {
        (Ok(m), Ok(t)) => (m, t),
        (Err(e), _) | (_, Err(e)) => {
            return json!({"ok": true, "says": format!("{}; not compared with main: {e}", plain()), "running": listed});
        }
    };
    let compare = |base: &str, head: &str| {
        gh(
            &format!("repos/{REPO}/compare/{base}...{head}"),
            r#""\(.status) \(.ahead_by)""#,
        )
    };
    let mut said = Vec::new();
    let mut red = false;
    for (commit, bins) in &groups {
        let (who, one) = names(bins);
        let (runs, says) = if one {
            ("runs", "doesn't")
        } else {
            ("run", "don't")
        };
        let c = short(commit);
        if *commit == "unknown" {
            red = true;
            said.push(format!(
                "{who} {says} say what commit {} built from (built before builds carried it)",
                if one { "it was" } else { "they were" }
            ));
            continue;
        }
        let to_main = compare(commit, &main);
        let (status, behind) = match to_main.as_deref().map(|s| s.split_once(' ')) {
            Ok(Some((s, n))) => (s.to_string(), n.parse::<u64>().unwrap_or(0)),
            _ => ("unknown".into(), 0),
        };
        if matches!(status.as_str(), "identical" | "ahead") {
            said.push(match behind {
                0 => format!("{who} {runs} {c}, main's head"),
                n => format!("{who} {runs} {c}, on main, {n} commit(s) behind"),
            });
            continue;
        }
        let has_tag = compare(&tag, commit)
            .is_ok_and(|s| s.starts_with("identical ") || s.starts_with("ahead "));
        if has_tag {
            said.push(format!(
                "{who} {runs} {c}, a branch build that contains {tag}"
            ));
        } else {
            red = true;
            said.push(format!(
                "{who} {runs} {c}, which isn't on main and doesn't contain {tag}"
            ));
        }
    }
    let mut out = json!({"ok": !red, "says": said.join("; "), "running": listed, "main": main, "release": tag});
    if red {
        out["fix"] = json!(format!(
            "install main {}: {SOURCE_REPAIR}, or for a published release {RELEASE_REPAIR}",
            short(&main)
        ));
        out["actor"] = json!("agent-runnable");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_install_restarts_only_what_starts_from_it_and_runs_something_else() {
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        let status = |daemon: &str| json!({"engine": {"commit": daemon}, "installed_engine": {"commit": new}});
        let senses = json!({"senses": [
            {"id": "mail", "connected": true, "health": {"commit": old}},
            {"id": "a2a", "connected": true, "health": {"commit": new}},
            {"id": "voice", "connected": false, "health": {"commit": old}},
            {"id": "imessage", "connected": true},
            {"id": "homemade", "connected": true, "health": {"commit": old}},
        ]});
        // Slugger after `update`, `down` and `up`: a new daemon with its old senses.
        assert_eq!(behind(&status(&new), Some(&senses), &new), ["sense-mail"]);
        assert_eq!(
            behind(&status(&old), Some(&senses), &new),
            ["daemon", "sense-mail"]
        );
        assert!(behind(&status(&new), None, &new).is_empty());
        // Its daemon starts from another directory, which this install didn't touch.
        assert!(behind(&status(&old), Some(&senses), &old).is_empty());
    }

    const MAIN: &str = "1111111111111111111111111111111111111111";
    const OLD: &str = "2222222222222222222222222222222222222222";
    const BRANCH: &str = "3333333333333333333333333333333333333333";
    const STRAY: &str = "4444444444444444444444444444444444444444";

    fn github(path: &str, _jq: &str) -> Result<String, String> {
        let compare = path.rsplit_once("compare/").map(|(_, c)| c);
        Ok(match (path, compare) {
            (p, _) if p.ends_with("commits/main") => MAIN.into(),
            (p, _) if p.contains("releases") => "v2-alpha.21".into(),
            (_, Some(c)) if c == format!("{MAIN}...{MAIN}") => "identical 0".into(),
            (_, Some(c)) if c == format!("{OLD}...{MAIN}") => "ahead 12".into(),
            (_, Some(c)) if c == format!("v2-alpha.21...{BRANCH}") => "ahead 2".into(),
            (_, Some(_)) => "diverged 3".into(),
            _ => return Err("HTTP 404: Not Found".into()),
        })
    }

    fn run(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(b, c)| (b.to_string(), c.to_string()))
            .collect()
    }

    #[test]
    fn running_lists_this_binary_the_daemon_and_each_connected_sense() {
        let health = json!({"engine": {"commit": MAIN}});
        let senses = json!({"senses": [
            {"id": "teams", "connected": true, "health": {"commit": OLD}},
            {"id": "mail", "connected": true, "health": {"status": "ready"}},
            {"id": "voice", "connected": false},
        ]});
        let got = running(Some(&health), Some(&senses));
        let bins: Vec<_> = got.iter().map(|(b, _)| b.as_str()).collect();
        assert_eq!(bins, ["ouro-v2", "daemon", "sense-teams", "sense-mail"]);
        assert_eq!(got[1].1, MAIN);
        assert_eq!(got[3].1, "unknown");
        assert_eq!(running(None, None).len(), 1);
    }

    #[test]
    fn builds_on_main_or_carrying_the_release_are_green() {
        let v = verdict(
            &run(&[
                ("ouro-v2", MAIN),
                ("daemon", MAIN),
                ("sense-a2a", OLD),
                ("sense-ahp", BRANCH),
            ]),
            Some(&github),
        );
        assert_eq!(v["ok"], true, "{v}");
        let says = v["says"].as_str().unwrap();
        assert!(
            says.contains("ouro-v2 and daemon run 111111111, main's head"),
            "{says}"
        );
        assert!(
            says.contains("sense-a2a runs 222222222, on main, 12 commit(s) behind"),
            "{says}"
        );
        assert!(
            says.contains("sense-ahp runs 333333333, a branch build that contains v2-alpha.21"),
            "{says}"
        );
        assert!(v.get("fix").is_none());
    }

    #[test]
    fn a_stray_or_unknown_build_is_red_and_the_fix_names_mains_commit() {
        let v = verdict(
            &run(&[
                ("ouro-v2", MAIN),
                ("daemon", STRAY),
                ("sense-teams", "unknown"),
                ("sense-ahp", "unknown"),
            ]),
            Some(&github),
        );
        assert_eq!(v["ok"], false);
        let says = v["says"].as_str().unwrap();
        assert!(
            says.contains(
                "daemon runs 444444444, which isn't on main and doesn't contain v2-alpha.21"
            ),
            "{says}"
        );
        assert!(
            says.contains("sense-teams and sense-ahp don't say what commit they were built from"),
            "{says}"
        );
        assert_eq!(
            v["fix"].as_str().unwrap().split(':').next(),
            Some("install main 111111111")
        );
        assert_eq!(v["actor"], "agent-runnable");
    }

    #[test]
    fn without_github_it_lists_the_commits_and_stays_green() {
        let v = verdict(&run(&[("ouro-v2", MAIN), ("daemon", "unknown")]), None);
        assert_eq!(v["ok"], true);
        assert_eq!(
            v["says"],
            "ouro-v2 runs 111111111; daemon runs unknown (`ouro-v2 doctor --probe` compares them with main)"
        );
        let unreachable = |_: &str, _: &str| -> Result<String, String> { Err("offline".into()) };
        let v = verdict(&run(&[("ouro-v2", MAIN)]), Some(&unreachable));
        assert_eq!(v["ok"], true);
        assert!(
            v["says"]
                .as_str()
                .unwrap()
                .ends_with("not compared with main: offline")
        );
    }

    #[test]
    fn a_release_and_a_local_build_outside_the_history_window_have_no_assumed_order() {
        let status = json!({
            "engine":{"commit": OLD, "version":"0.1.0", "on_main":true},
            "installed_engine":{"commit": MAIN, "version":"v2-alpha.20", "on_main":true},
        });
        let result = report(Some(&status), None, None);
        assert_eq!(result["ok"], false);
        assert!(
            result["says"]
                .as_str()
                .unwrap()
                .contains("can't tell which build is newer")
        );
        assert_eq!(result["missing_commits"], json!([]));
    }

    #[test]
    fn a_running_sense_can_lag_after_the_files_are_updated() {
        let mut status = json!({
            "engine":{"commit": MAIN}, "installed_engine":{"commit": MAIN},
            "installed_senses":{"sense-imessage":{"commit": MAIN}},
        });
        let live = json!({"senses":[
            {"id":"imessage","connected":true,"health":{"commit":OLD}},
            {"id":"teams","connected":false,"health":{"commit":OLD}},
            {"id":"custom","connected":true,"health":{"commit":BRANCH}}
        ]});
        let result = report(Some(&status), Some(&live), None);
        assert_eq!(result["ok"], false);
        assert_eq!(
            result["sense_issues"],
            json!([
                {"binary":"sense-imessage", "source":"running", "commit":OLD, "problem":"different"}
            ])
        );
        assert!(result["fix"].as_str().unwrap().contains("ouro-v2 restart"));
        status["installed_build_unknown"] = json!(true);
        assert_eq!(
            report(Some(&status), Some(&live), None)["fix"],
            RELEASE_REPAIR
        );
        status["installed_build_unknown"] = json!(false);
        status["installed_engine"]["commit"] = json!(STRAY);
        assert!(
            report(Some(&status), Some(&live), None)["fix"]
                .as_str()
                .unwrap()
                .starts_with("compare")
        );
    }

    #[test]
    fn release_order_is_evidence_but_a_different_commit_alone_is_not() {
        let status = json!({
            "engine":{"commit":MAIN,"version":"v2-alpha.20"},
            "installed_engine":{"commit":MAIN,"version":"v2-alpha.20"},
            "installed_senses":{
                "sense-imessage":{"commit":OLD,"version":"v2-alpha.9"},
                "sense-mail":{"commit":BRANCH},
                "sense-teams":{"problem":"missing"},
                "sense-voice":{"problem":"unverified"}
            },
        });
        let result = report(Some(&status), None, None);
        assert_eq!(result["ok"], false);
        assert_eq!(result["sense_issues"][0]["problem"], "older");
        assert_eq!(result["sense_issues"][1]["problem"], "different");
        assert!(
            result["says"]
                .as_str()
                .unwrap()
                .contains("sense-teams is missing")
        );
        assert!(
            result["says"]
                .as_str()
                .unwrap()
                .contains("sense-voice has no verifiable build record")
        );
        assert_eq!(result["fix"], RELEASE_REPAIR);
    }

    #[test]
    fn an_old_daemon_cannot_claim_a_verified_install_or_be_mistaken_for_a_newer_cli() {
        let mut status = json!({"engine":{"version":"v2-alpha.17", "commit": OLD}});
        let legacy = report(Some(&status), None, None);
        assert_eq!(legacy["ok"], false);
        assert_eq!(legacy["installed_verified"], false);
        assert!(legacy["says"].as_str().unwrap().contains("unverified"));
        status["installed_build_unknown"] = json!(true);
        let missing = report(Some(&status), None, None);
        assert_eq!(missing["ok"], false);
        assert!(missing["says"].as_str().unwrap().contains("launch file"));
        status["installed_build_unknown"] = json!(false);
        status["installed_engine"] = status["engine"].clone();
        assert_eq!(report(Some(&status), None, None)["ok"], true);
        status["installed_engine"] = json!({"version":"v2-alpha.18","commit": MAIN});
        let result = report(Some(&status), None, None);
        assert_eq!(result["ok"], false);
        assert!(result["fix"].as_str().unwrap().contains("restart"));
    }
}
