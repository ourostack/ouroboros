//! Doctor's `build` line: which commit each running binary was built from (this `ouro-v2`, the
//! daemon, each connected sense), and under `--probe` whether that is on main. Lanes install
//! their own builds over each other; this line says what a machine actually runs.

use crate::auto_update::Restarting;
use ouro_core::exec::OutputOnceEnded;
use serde_json::{Value, json};
use std::process::Command;

/// Asks GitHub through `gh api <path> --jq <jq>`.
pub(crate) type Github<'a> = &'a dyn Fn(&str, &str) -> Result<String, NoAnswer>;

/// Why GitHub gave no answer, in a few words. None of these says how the thing asked about is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NoAnswer {
    /// GitHub knows no such thing, or this sign-in may not see it.
    Missing(String),
    /// `gh` isn't here, or its sign-in is refused: someone has to fix that.
    NoAccess(String),
    /// A rate limit, a fault at GitHub or no network: it clears by itself.
    NotNow(String),
}

impl NoAnswer {
    /// Reads what `gh api` printed on stderr when it failed.
    pub(crate) fn read(stderr: &str) -> Self {
        let line = stderr.lines().find(|l| !l.trim().is_empty());
        let line = line.unwrap_or("`gh` failed and didn't say why").trim();
        let line = line.strip_prefix("gh: ").unwrap_or(line);
        // A rate limit goes on about the account and how to reach support.
        let mut why = line.split(". ").next().unwrap_or(line).to_string();
        let status = line.rsplit_once("(HTTP ").map(|(_, s)| s);
        let status = status.or(line.strip_prefix("HTTP ")).unwrap_or_default();
        let status = status.get(..3).unwrap_or_default();
        if !why.contains(status) {
            why += &format!(" (HTTP {status})");
        }
        let limited = line.to_lowercase().contains("rate limit");
        match status {
            "404" => Self::Missing(why),
            "401" => Self::NoAccess(why),
            "403" if !limited => Self::NoAccess(why),
            _ if stderr.contains("gh auth login") => Self::NoAccess(why),
            _ => Self::NotNow(why),
        }
    }

    pub(crate) fn why(&self) -> &str {
        let (Self::Missing(why) | Self::NoAccess(why) | Self::NotNow(why)) = self;
        why
    }
}

const REPO: &str = crate::updater::DEFAULT_REPO;

/// Runs `gh api`.
pub(crate) fn gh_api(path: &str, jq: &str) -> Result<String, NoAnswer> {
    let mut gh = Command::new("gh");
    gh.env("PATH", ouro_core::exec::tool_path())
        .args(["api", path, "--jq", jq]);
    ouro_core::exec::find_program(&mut gh);
    let out = gh
        .output_once_ended()
        .map_err(|e| NoAnswer::NoAccess(format!("couldn't run `gh`: {e}")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(NoAnswer::read(&String::from_utf8_lossy(&out.stderr)))
    }
}

/// Each running binary and its commit: this `ouro-v2` and, from the daemon's `status`, the daemon
/// and each connected sense that has reported its health since it connected (see [`unheard`]).
/// `unknown` for a binary built before builds carried their commit.
pub(crate) fn running(status: Option<&Value>) -> Vec<(String, String)> {
    let mut out = vec![(
        "ouro-v2".to_string(),
        ouro_core::build::commit().to_string(),
    )];
    let Some(status) = status else { return out };
    out.push(("daemon".into(), commit_of(&status["engine"]["commit"])));
    for s in connected(status).filter(|s| s["health"].is_object()) {
        out.push((sense_binary(s), runs_commit(status, s)));
    }
    out
}

/// The commit whose code `sense` runs: the daemon's, when the file installed from that commit has
/// the same code as the sense, which a restart then left running ([`crate::restart_cli`]).
fn runs_commit(status: &Value, sense: &Value) -> String {
    let file = &status["installed_senses"][sense_binary(sense)];
    let same_code = file["code"].is_string() && file["code"] == sense["health"]["code"];
    let current = file["commit"].is_string() && file["commit"] == status["engine"]["commit"];
    commit_of(if same_code && current {
        &file["commit"]
    } else {
        &sense["health"]["commit"]
    })
}

/// Whether the running sense `name` says which source it was built from.
fn says_code(status: &Value, name: &str) -> bool {
    connected(status).any(|s| {
        sense_binary(s) == name && !s["health"]["code"].is_null() && s["health"]["code"] != ""
    })
}

/// Each connected sense that hasn't reported its health yet. The first report, which carries the
/// commit, comes one heartbeat interval after it connects, so its absence says nothing of the build.
fn unheard(status: &Value) -> Vec<String> {
    connected(status)
        .filter(|s| !s["health"].is_object())
        .map(sense_binary)
        .collect()
}

fn connected(status: &Value) -> impl Iterator<Item = &Value> {
    let senses = status["senses"]["senses"].as_array().into_iter().flatten();
    senses.filter(|s| s["connected"] == json!(true))
}

fn sense_binary(sense: &Value) -> String {
    format!("sense-{}", sense["id"].as_str().unwrap_or("?"))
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

fn sense_issues(
    status: &Value,
    running: &[(String, String)],
    moving: Option<&Restarting>,
    says: &mut String,
) -> Vec<Value> {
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
        } else if moving.is_some_and(|m| commit == Some(m.commit.as_str())) {
            // From the build the job moves this agent onto, which is older when it puts one back.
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
            // The job restarts the daemon first and then each sense, so either can be ahead. One that
            // says its code may be from before both, kept because that hadn't changed.
            && moving.is_none_or(|m| ![&m.commit, &m.from].contains(&live) && !says_code(status, name))
            && !(name == "sense-voice" && on_a_call(status))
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

/// Whether the voice sense says a phone call is on. A restart leaves it on its old build until then.
pub(crate) fn on_a_call(status: &Value) -> bool {
    let mut senses = status["senses"]["senses"].as_array().into_iter().flatten();
    senses.any(|s| {
        s["id"] == "voice" && s["connected"] == true && s["health"]["live"].as_u64() > Some(0)
    })
}

/// What still runs another build than `commit`, the one now where the daemon starts: the daemon
/// itself and any connected sense. Empty when the daemon starts from somewhere else.
pub(crate) fn behind(status: &Value, commit: &str) -> Vec<String> {
    if status["installed_engine"]["commit"] != commit {
        return Vec::new();
    }
    let ships = |bin: &str| ouro_core::build::release_binaries().any(|b| b == bin);
    running(Some(status))
        .into_iter()
        .skip(1) // This CLI, which runs nothing for the agent.
        .filter(|(bin, live)| bin == "daemon" || (ships(bin) && live != "unknown"))
        .filter(|(_, live)| live != commit)
        .map(|(bin, _)| bin)
        .collect()
}

/// Extend the existing running-build verdict with evidence from the daemon's launch path.
/// An unrelated invoking CLI is never evidence that the daemon needs a restart. `silent` is why a
/// daemon that runs didn't give its status: what is missing then says nothing about its build, and
/// only a build it or a connected sense named can still be a fault. While the update job is
/// `restarting` agents onto what it installed, one still on the old build is not a fault either.
pub(crate) fn report(
    status: Option<&Value>,
    silent: Option<&str>,
    github: Option<Github>,
    restarting: Option<&Restarting>,
) -> Value {
    let running = running(status);
    if let Some(why) = silent {
        let (cli, named) = running.split_at(1);
        let mut says = format!("ouro-v2 runs {}", short(&cli[0].1));
        let mut out = json!({"ok": true});
        if !named.is_empty() {
            out = verdict(named, github);
            says.push_str(&format!("; {}", out["says"].as_str().unwrap_or_default()));
        }
        out["says"] = json!(format!("{says}; installed build unproven: {why}"));
        out["running"] = json!(
            running
                .iter()
                .map(|(b, c)| json!({"binary": b, "commit": c}))
                .collect::<Vec<_>>()
        );
        out["installed_verified"] = json!(false);
        out["unread"] = json!(true);
        return out;
    }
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
    let moving = restarting.filter(|r| {
        !unverified
            && installed["commit"] == r.commit
            && running
                .iter()
                .any(|(bin, live)| bin != "ouro-v2" && *live != r.commit)
    });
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
    } else if unknown && moving.is_none() {
        says.push_str("; can't tell which build is newer");
    }
    if let Some(r) = moving {
        let at = ouro_arc::format_iso8601_utc(r.at_ms);
        says.push_str(&if r.back {
            format!("; the update job put {} back at {at} and restarts each agent here onto it once it has no turn running (or at once, if the newer build failed)", r.tag)
        } else {
            format!("; the update job installed {} at {at} and restarts each agent here onto it once it has no turn running (or at once, if the release is urgent or had waited a day), or puts the old build back if one is busy for an hour", r.tag)
        });
        out["restarting"] = json!(r);
    }
    let (behind, unknown) = (behind && moving.is_none(), unknown && moving.is_none());
    let issues = sense_issues(status, &running, moving, &mut says);
    out["sense_issues"] = json!(issues);
    let unheard = unheard(status);
    if !unheard.is_empty() {
        let (who, one) = names(&unheard);
        says.push_str(&format!(
            "; {who} {} just connected and will say what build {} within seconds",
            if one { "has" } else { "have" },
            if one { "it runs" } else { "they run" }
        ));
    }
    out["says"] = json!(says);
    // Whether a branch build carries the release is GitHub's to say, when it was asked.
    let off_main = daemon["on_main"] == false && !out["main"].is_string() && out["unread"] != true;
    if out["ok"] == true && (behind || unknown || off_main || !issues.is_empty()) {
        out["ok"] = json!(false);
        out["actor"] = json!("agent-runnable");
        let restart = format!(
            "run `ouro-v2 restart --agent {}`, which restarts the daemon, and each sense whose code changed, on the installed build",
            status["agent"]
                .as_str()
                .map_or("<agent>".into(), ouro_core::ouro_cli::shell_word)
        );
        out["fix"] = json!(
            if unknown && !off_main && !unverified && installed["commit"].is_string() {
                "compare the commits in a full checkout before restarting: `git log --oneline <running>...<installed>`"
            } else if issues.iter().any(|issue| issue["source"] == "installed") {
                if release(daemon).is_some() {
                    RELEASE_REPAIR
                } else {
                    SOURCE_REPAIR
                }
            } else if unverified
                || off_main
                || (installed["on_main"] == false && out["unread"] != true)
            {
                RELEASE_REPAIR
            } else {
                &restart
            }
        );
    }
    if !unheard.is_empty() {
        // An earlier fault in one of these has not cleared. Set last: `unread` above is GitHub's.
        out["unread"] = json!(true);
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

/// The tag of the newest published v2 release, or nothing when there is none.
fn newest_release(gh: Github) -> Result<String, NoAnswer> {
    let refs = gh(
        &format!("repos/{REPO}/git/matching-refs/tags/v2-"),
        ".[].ref",
    )?;
    for tag in crate::updater::newest_first(refs.lines()) {
        match gh(&format!("repos/{REPO}/releases/tags/{tag}"), ".tag_name") {
            // Tagged, and its release isn't published yet.
            Err(NoAnswer::Missing(_)) => {}
            answer => return answer,
        }
    }
    Ok(String::new())
}

/// The `build` entry of the report. Without `github` it lists the commits; with it, each commit
/// is compared with main and the newest v2 release: red when one is neither on main nor contains
/// that release, or doesn't say its commit, and `unread` when GitHub didn't answer for one.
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
    let tag = newest_release(gh);
    let unread = |why: &str| json!({"ok": true, "unread": true, "says": format!("{}; not compared with main: {why}", plain()), "running": listed});
    let (main, tag) = match (main, tag) {
        (Ok(m), Ok(t)) => (m, t),
        (Err(e), _) | (_, Err(e)) => return unread(e.why()),
    };
    let compare = |base: &str, head: &str| {
        gh(
            &format!("repos/{REPO}/compare/{base}...{head}"),
            r#""\(.status) \(.ahead_by)""#,
        )
    };
    let mut said = Vec::new();
    let (mut red, mut unread) = (false, false);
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
        let (status, behind) = to_main
            .as_deref()
            .ok()
            .and_then(|s| s.split_once(' '))
            .map_or(("", 0), |(s, n)| (s, n.parse::<u64>().unwrap_or(0)));
        if matches!(status, "identical" | "ahead") {
            said.push(match behind {
                0 => format!("{who} {runs} {c}, main's head"),
                n => format!("{who} {runs} {c}, on main, {n} commit(s) behind"),
            });
            continue;
        }
        let to_tag = match tag.as_str() {
            "" => Err(NoAnswer::NotNow(
                "GitHub has no published v2 release".into(),
            )),
            tag => compare(tag, commit),
        };
        let has_tag = to_tag
            .as_deref()
            .is_ok_and(|s| s.starts_with("identical ") || s.starts_with("ahead "));
        // A commit GitHub doesn't know is an answer: it isn't on main.
        let unasked = [&to_main, &to_tag].into_iter().find_map(|r| match r {
            Err(NoAnswer::Missing(_)) | Ok(_) => None,
            Err(e) => Some(e.why()),
        });
        if has_tag {
            said.push(format!(
                "{who} {runs} {c}, a branch build that contains {tag}"
            ));
        } else if let Some(why) = unasked {
            unread = true;
            said.push(format!(
                "{who} {runs} {c}, not fully compared with main and the newest release: {why}"
            ));
        } else {
            red = true;
            said.push(format!(
                "{who} {runs} {c}, which isn't on main and doesn't contain {tag}"
            ));
        }
    }
    let mut out = json!({"ok": !red, "unread": unread, "says": said.join("; "), "running": listed, "main": main, "release": tag});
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
        let senses = json!({"senses": [
            {"id": "mail", "connected": true, "health": {"commit": old}},
            {"id": "a2a", "connected": true, "health": {"commit": new}},
            {"id": "voice", "connected": false, "health": {"commit": old}},
            {"id": "imessage", "connected": true},
            {"id": "homemade", "connected": true, "health": {"commit": old}},
        ]});
        let status = |daemon: &str| json!({"engine": {"commit": daemon}, "installed_engine": {"commit": new}, "senses": senses});
        // Slugger after `update`, `down` and `up`: a new daemon with its old senses.
        assert_eq!(behind(&status(&new), &new), ["sense-mail"]);
        assert_eq!(behind(&status(&old), &new), ["daemon", "sense-mail"]);
        // Its daemon starts from another directory, which this install didn't touch.
        assert!(behind(&status(&old), &old).is_empty());
    }

    #[test]
    fn a_sense_left_running_with_the_same_code_is_not_behind() {
        let (kept, was, now) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let status = |daemon: &str, file: &str, code: &str| {
            json!({"engine": {"commit": daemon}, "installed_engine": {"commit": file},
                "installed_senses": {"sense-mail": {"commit": file, "code": "aa"}},
                "senses": {"senses": [{"id": "mail", "connected": true,
                    "health": {"commit": kept, "code": code}}]}})
        };
        assert!(behind(&status(&was, &was, "aa"), &was).is_empty());
        assert_eq!(behind(&status(&was, &was, "bb"), &was), ["sense-mail"]);
        let issues = |status: &Value, moving: Option<&Restarting>| {
            sense_issues(status, &running(Some(status)), moving, &mut String::new())
        };
        assert!(issues(&status(&was, &was, "aa"), None).is_empty());
        assert_eq!(
            issues(&status(&was, &was, "bb"), None)[0]["source"],
            "running"
        );
        // The next update is installed and waits to restart the agent.
        let moving = Restarting {
            tag: "v2-2.0.3".into(),
            commit: now.clone(),
            from: was.clone(),
            at_ms: 0,
            pid: 42,
            ..Default::default()
        };
        assert!(issues(&status(&was, &now, "aa"), Some(&moving)).is_empty());
    }

    #[test]
    fn an_old_voice_sense_is_no_fault_while_it_finishes_a_call() {
        let (old, new) = ("a".repeat(40), "b".repeat(40));
        let issues = |live: u64| {
            let status = json!({"engine": {"commit": new}, "installed_engine": {"commit": new},
                "senses": {"senses": [{"id": "voice", "connected": true,
                    "health": {"commit": old, "live": live}}]}});
            sense_issues(&status, &running(Some(&status)), None, &mut String::new())
                .iter()
                .filter(|i| i["source"] == "running")
                .count()
        };
        assert_eq!((issues(1), issues(0)), (0, 1));
    }

    const MAIN: &str = "1111111111111111111111111111111111111111";
    const OLD: &str = "2222222222222222222222222222222222222222";
    const BRANCH: &str = "3333333333333333333333333333333333333333";
    const STRAY: &str = "4444444444444444444444444444444444444444";

    fn github(path: &str, _jq: &str) -> Result<String, NoAnswer> {
        let compare = path.rsplit_once("compare/").map(|(_, c)| c);
        Ok(match (path, compare) {
            (p, _) if p.ends_with("commits/main") => MAIN.into(),
            // alpha.22 is tagged and not published yet.
            (p, _) if p.contains("matching-refs") => {
                "refs/tags/v2-alpha.9\nrefs/tags/v2-alpha.21\nrefs/tags/v2-alpha.22".into()
            }
            (p, _) if p.ends_with("releases/tags/v2-alpha.21") => "v2-alpha.21".into(),
            (_, Some(c)) if c == format!("{MAIN}...{MAIN}") => "identical 0".into(),
            (_, Some(c)) if c == format!("{OLD}...{MAIN}") => "ahead 12".into(),
            (_, Some(c)) if c == format!("v2-alpha.21...{BRANCH}") => "ahead 2".into(),
            (_, Some(_)) => "diverged 3".into(),
            _ => return Err(NoAnswer::read("gh: Not Found (HTTP 404)")),
        })
    }

    fn run(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(b, c)| (b.to_string(), c.to_string()))
            .collect()
    }

    #[test]
    fn running_lists_this_binary_the_daemon_and_each_connected_sense() {
        let status = json!({"engine": {"commit": MAIN}, "senses": {"senses": [
            {"id": "teams", "connected": true, "health": {"commit": OLD}},
            {"id": "mail", "connected": true, "health": {"status": "ready"}},
            {"id": "voice", "connected": false},
        ]}});
        let got = running(Some(&status));
        let bins: Vec<_> = got.iter().map(|(b, _)| b.as_str()).collect();
        assert_eq!(bins, ["ouro-v2", "daemon", "sense-teams", "sense-mail"]);
        assert_eq!(got[1].1, MAIN);
        assert_eq!(got[3].1, "unknown");
        assert_eq!(running(None).len(), 1);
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
        let unreachable = |_: &str, _: &str| Err(NoAnswer::NotNow("offline".into()));
        let v = verdict(&run(&[("ouro-v2", MAIN)]), Some(&unreachable));
        assert_eq!(v["ok"], true);
        assert_eq!(v["unread"], true, "an earlier fault has not cleared");
        assert!(
            v["says"]
                .as_str()
                .unwrap()
                .ends_with("not compared with main: offline")
        );
    }

    #[test]
    fn a_comparison_github_did_not_finish_recommends_no_reinstall() {
        let limited = || NoAnswer::read("gh: API rate limit exceeded for user ID 1. (HTTP 403)");
        let status = json!({"engine": {"commit": BRANCH, "on_main": false},
            "installed_engine": {"commit": BRANCH, "on_main": false}});
        // GitHub stops answering at the first question, at main's comparison or at the release's.
        for refused in ["commits/main", &format!("...{MAIN}"), "compare/v2-"] {
            let github = |path: &str, jq: &str| match path.contains(refused) {
                true => Err(limited()),
                false => github(path, jq),
            };
            let running = run(&[("daemon", BRANCH)]);
            let v = verdict(&running, Some(&github));
            if refused.starts_with("...") {
                // The release's own comparison was enough.
                assert_eq!(
                    (&v["ok"], &v["unread"]),
                    (&json!(true), &json!(false)),
                    "{v}"
                );
                continue;
            }
            assert_eq!(
                (&v["ok"], &v["unread"]),
                (&json!(true), &json!(true)),
                "{v}"
            );
            assert!(v["fix"].is_null(), "{v}");
            let says = v["says"].as_str().unwrap_or_default();
            assert!(
                says.contains("compared with main") && says.contains(": API rate limit"),
                "{v}"
            );
        }
        // Nor does the daemon's own word that its build wasn't on main.
        let refused = |_: &str, _: &str| Err(limited());
        let v = report(Some(&status), None, Some(&refused), None);
        assert_eq!(v["ok"], true, "{v}");
        // A daemon that is only behind the installed branch build is restarted onto it.
        let mut behind = status.clone();
        behind["agent"] = json!("slugger");
        behind["installed_engine"]["commit"] = json!(OLD);
        behind["missing_commits"] = json!([OLD]);
        let v = report(Some(&behind), None, Some(&refused), None);
        assert!(
            v["fix"]
                .as_str()
                .is_some_and(|f| f.contains("ouro-v2 restart")),
            "{v}"
        );
        // With no v2 release to be found, a build on main is still green and an unknown one red.
        let no_tag = |path: &str, jq: &str| match path.contains("matching-refs") {
            true => Ok(String::new()),
            false => github(path, jq),
        };
        let judged = |commit: &str| {
            let v = verdict(&run(&[("daemon", commit)]), Some(&no_tag));
            (v["ok"] == true, v["unread"] == true)
        };
        assert_eq!(judged(OLD), (true, false));
        assert_eq!(judged("unknown"), (false, false));
        assert_eq!(judged(BRANCH), (true, true));
        // One that GitHub doesn't know at all was never pushed: that is an answer.
        let unknown = |path: &str, jq: &str| match path.contains("compare/") {
            true => Err(NoAnswer::read("gh: Not Found (HTTP 404)")),
            false => github(path, jq),
        };
        assert_eq!(
            verdict(&run(&[("daemon", STRAY)]), Some(&unknown))["ok"],
            false
        );
    }

    #[test]
    fn what_gh_prints_says_whether_the_fault_clears_by_itself() {
        use NoAnswer::{Missing, NoAccess, NotNow};
        for (stderr, read) in [
            (
                "gh: API rate limit exceeded for user ID 1. If you reach out to GitHub Support for help, please include the request ID A:B. (HTTP 403)\n",
                NotNow("API rate limit exceeded for user ID 1 (HTTP 403)".into()),
            ),
            (
                "gh: You have exceeded a secondary rate limit (HTTP 429)",
                NotNow("You have exceeded a secondary rate limit (HTTP 429)".into()),
            ),
            ("gh: HTTP 503", NotNow("HTTP 503".into())),
            (
                "error connecting to api.github.com\ncheck your internet connection or https://githubstatus.com",
                NotNow("error connecting to api.github.com".into()),
            ),
            ("", NotNow("`gh` failed and didn't say why".into())),
            (
                "gh: Not Found (HTTP 404)",
                Missing("Not Found (HTTP 404)".into()),
            ),
            (
                "gh: Bad credentials (HTTP 401)\nTry authenticating with:  gh auth login",
                NoAccess("Bad credentials (HTTP 401)".into()),
            ),
            (
                "gh: Resource not accessible by personal access token (HTTP 403)",
                NoAccess("Resource not accessible by personal access token (HTTP 403)".into()),
            ),
            (
                "To get started with GitHub CLI, please run:  gh auth login",
                NoAccess("To get started with GitHub CLI, please run:  gh auth login".into()),
            ),
        ] {
            assert_eq!(NoAnswer::read(stderr), read);
        }
    }

    #[test]
    fn a_release_and_a_local_build_outside_the_history_window_have_no_assumed_order() {
        let status = json!({
            "engine":{"commit": OLD, "version":"0.1.0", "on_main":true},
            "installed_engine":{"commit": MAIN, "version":"v2-alpha.20", "on_main":true},
        });
        let result = report(Some(&status), None, None, None);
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
            "agent": "slugger",
            "engine":{"commit": MAIN}, "installed_engine":{"commit": MAIN},
            "installed_senses":{"sense-imessage":{"commit": MAIN}},
        });
        status["senses"] = json!({"senses":[
            {"id":"imessage","connected":true,"health":{"commit":OLD}},
            {"id":"teams","connected":false,"health":{"commit":OLD}},
            {"id":"custom","connected":true,"health":{"commit":BRANCH}}
        ]});
        let result = report(Some(&status), None, None, None);
        assert_eq!(result["ok"], false);
        assert_eq!(
            result["sense_issues"],
            json!([
                {"binary":"sense-imessage", "source":"running", "commit":OLD, "problem":"different"}
            ])
        );
        assert!(result["fix"].to_string().contains("--agent slugger`"));
        status["installed_build_unknown"] = json!(true);
        assert_eq!(
            report(Some(&status), None, None, None)["fix"],
            RELEASE_REPAIR
        );
        status["installed_build_unknown"] = json!(false);
        status["installed_engine"]["commit"] = json!(STRAY);
        assert!(
            report(Some(&status), None, None, None)["fix"]
                .as_str()
                .unwrap()
                .starts_with("compare")
        );
    }

    #[test]
    fn a_sense_is_not_called_an_old_build_before_its_first_health_report() {
        let build = json!({"commit": MAIN, "on_main": true});
        let status = |health: Value| {
            json!({
                "engine": build, "installed_engine": build,
                "senses": {"senses": [{"id": "imessage", "connected": true, "health": health}]},
            })
        };
        // Without this test's own binary, whose commit isn't one the made-up GitHub knows.
        let judged = |health| verdict(&running(Some(&status(health)))[1..], Some(&github));
        let waiting = judged(Value::Null);
        assert_eq!(waiting["ok"], true, "{waiting}");
        assert!(waiting.get("fix").is_none(), "{waiting}");
        assert_eq!(judged(json!({"commit": MAIN}))["ok"], true);
        // One that reports its health and names no commit is an old build.
        let old = judged(json!({"status": "ready", "commit": ""}));
        assert_eq!(old["ok"], false, "{old}");
        assert!(
            old["says"]
                .to_string()
                .contains("sense-imessage doesn't say")
        );

        let waiting = report(Some(&status(Value::Null)), None, None, None);
        assert_eq!(waiting["ok"], true, "{waiting}");
        assert_eq!(waiting["unread"], true, "an earlier fault has not cleared");
        let says = waiting["says"].to_string();
        assert!(says.contains("sense-imessage has just connected"), "{says}");
        let reported = report(Some(&status(json!({"commit": MAIN}))), None, None, None);
        assert_ne!(reported["unread"], true, "{reported}");

        // A fault GitHub has nothing to do with is still told while a sense is waited for.
        let mut stray = status(Value::Null);
        stray["engine"]["on_main"] = json!(false);
        let stray = report(Some(&stray), None, None, None);
        assert_eq!(stray["ok"], false, "{stray}");
        assert_eq!(stray["fix"], RELEASE_REPAIR);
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
        let result = report(Some(&status), None, None, None);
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
        let legacy = report(Some(&status), None, None, None);
        assert_eq!(legacy["ok"], false);
        assert_eq!(legacy["installed_verified"], false);
        assert!(legacy["says"].as_str().unwrap().contains("unverified"));
        status["installed_build_unknown"] = json!(true);
        let missing = report(Some(&status), None, None, None);
        assert_eq!(missing["ok"], false);
        assert!(missing["says"].as_str().unwrap().contains("launch file"));
        status["installed_build_unknown"] = json!(false);
        status["installed_engine"] = status["engine"].clone();
        assert_eq!(report(Some(&status), None, None, None)["ok"], true);
        status["installed_engine"] = json!({"version":"v2-alpha.18","commit": MAIN});
        let result = report(Some(&status), None, None, None);
        assert_eq!(result["ok"], false);
        assert!(result["fix"].as_str().unwrap().contains("restart"));
    }

    /// The daemon on the build before, with v2-alpha.21 (`MAIN`) installed under it.
    fn waiting() -> Value {
        json!({
            "agent": "slugger",
            "engine": {"commit": OLD, "version": "v2-alpha.20", "on_main": true},
            "installed_engine": {"commit": MAIN, "version": "v2-alpha.21", "on_main": true},
            "installed_senses": {"sense-mail": {"commit": MAIN, "version": "v2-alpha.21"}},
            "senses": {"senses": [{"id": "mail", "connected": true, "health": {"commit": OLD}}]},
        })
    }

    /// The report while launchd runs the job as `job`, and the job's record says it installed
    /// `commit` as process 42.
    fn during(status: &Value, job: Option<&str>, commit: Option<&str>) -> Value {
        let state = crate::auto_update::State {
            restarting: commit.map(|commit| Restarting {
                tag: "v2-alpha.21".into(),
                commit: commit.into(),
                from: if commit == OLD { MAIN } else { OLD }.into(),
                at_ms: 1_766_880_000_000,
                pid: 42,
                back: commit == OLD,
                ..Default::default()
            }),
            ..Default::default()
        };
        let launchd = |program: &str, _: &[&str]| match (program, job) {
            ("id", _) => Ok("501\n".to_string()),
            (_, Some(pid)) => Ok(format!("job = {{\n\tstate = running\n\tpid = {pid}\n}}")),
            _ => Err("Could not find service".into()),
        };
        let now = crate::auto_update::restarting(state, &launchd);
        report(Some(status), None, None, now.as_ref())
    }

    #[test]
    fn an_update_waiting_to_restart_the_agent_is_not_red() {
        let result = during(&waiting(), Some("42"), Some(MAIN));
        assert_eq!(result["ok"], true, "{result}");
        assert!(result["fix"].is_null(), "{result}");
        let says = result["says"].as_str().unwrap();
        assert!(
            says.contains("the update job installed v2-alpha.21 at 2025-12-28T00:00:00")
                && says.contains("restarts each agent here onto it once it has no turn running"),
            "{says}"
        );
        // The line others read, whose colour is what wakes an agent.
        let lines = crate::doctor_report::lines(&json!({"build": result}));
        let line = lines.iter().find(|l| l.area == "build").unwrap();
        assert!(line.ok && line.fix.is_none(), "{:?}", line.says);

        // A sense that started again during the wait runs the new release already.
        let mut status = waiting();
        status["senses"]["senses"][0]["health"]["commit"] = json!(MAIN);
        assert_eq!(during(&status, Some("42"), Some(MAIN))["ok"], true);
        // The new daemon is up, and the job hasn't restarted this sense yet.
        let mut after = waiting();
        after["engine"] = after["installed_engine"].clone();
        assert_eq!(during(&after, Some("42"), Some(MAIN))["ok"], true);
        assert_eq!(during(&after, None, Some(MAIN))["ok"], false);
        // A daemon from a local build has no order against a release, but the job knows.
        status["engine"]["version"] = json!("0.1.0");
        assert_eq!(during(&status, Some("42"), Some(MAIN))["ok"], true);
    }

    #[test]
    fn a_release_being_put_back_is_not_red_and_is_not_offered_again() {
        let old = json!({"commit": OLD, "version": "v2-alpha.20", "on_main": true});
        let mut status = waiting();
        status["engine"] = status["installed_engine"].clone();
        status["installed_engine"] = old.clone();
        status["installed_senses"]["sense-mail"] = old;
        status["senses"]["senses"][0]["health"]["commit"] = json!(MAIN);
        let result = during(&status, Some("42"), Some(OLD));
        assert_eq!(result["ok"], true, "{result}");
        assert!(result["fix"].is_null(), "{result}");
        let says = result["says"].as_str().unwrap();
        assert!(says.contains("put v2-alpha.21 back"), "{says}");
        assert_eq!(during(&status, None, Some(OLD))["ok"], false);
    }

    #[test]
    fn a_daemon_behind_with_no_update_under_way_is_still_red() {
        for (what, job, commit) in [
            ("the job is gone", None, Some(MAIN)),
            ("the record is an earlier job's", Some("43"), Some(MAIN)),
            ("the job installed nothing", Some("42"), None),
            (
                "someone installed another build since",
                Some("42"),
                Some(STRAY),
            ),
        ] {
            let result = during(&waiting(), job, commit);
            assert_eq!(result["ok"], false, "{what}");
            let fix = result["fix"].as_str().unwrap();
            assert!(fix.contains("restart --agent slugger"), "{what}: {fix}");
        }
    }

    #[test]
    fn an_update_under_way_hides_no_other_fault() {
        let mut status = waiting();
        status["installed_senses"]["sense-mail"] = json!({"problem": "missing"});
        let result = during(&status, Some("42"), Some(MAIN));
        assert_eq!(result["ok"], false);
        assert_eq!(result["sense_issues"][0]["binary"], "sense-mail");
        assert_eq!(result["fix"], RELEASE_REPAIR);

        let mut status = waiting();
        status["engine"]["on_main"] = json!(false);
        assert_eq!(during(&status, Some("42"), Some(MAIN))["ok"], false);

        let mut status = waiting();
        status["senses"]["senses"][0]["health"]["commit"] = json!(BRANCH);
        assert_eq!(during(&status, Some("42"), Some(MAIN))["ok"], false);
    }

    #[test]
    fn a_daemon_too_slow_to_give_its_status_is_not_told_to_update_or_restart() {
        // What `/v1/health` and `/v1/senses` still say, which never name the installed build.
        let part = json!({"engine": {"commit": MAIN}, "senses": {"senses": [
            {"id": "mail", "connected": true, "health": {"commit": MAIN}}]}});
        let why = "the daemon is running (pid 7) but didn't give its status: timed out";
        for status in [None, Some(&part)] {
            let slow = report(status, Some(why), None, None);
            assert_eq!(slow["ok"], true, "{slow}");
            assert_eq!(slow["unread"], true, "an earlier fault has not cleared");
            assert!(slow["fix"].is_null(), "{slow}");
            assert!(slow["says"].as_str().unwrap().ends_with(why), "{slow}");
        }
        // This command's own build, which GitHub doesn't find on main, says nothing of the daemon's.
        for status in [None, Some(&part)] {
            let own = report(status, Some(why), Some(&github), None);
            assert_eq!(own["ok"], true, "{own}");
            assert!(own["fix"].is_null(), "{own}");
            assert_eq!(own["running"][0]["binary"], "ouro-v2", "{own}");
        }
        let stray = json!({"engine": {"commit": STRAY}, "senses": {"senses": []}});
        let named = report(Some(&stray), Some(why), Some(&github), None);
        assert_eq!(named["ok"], false, "{named}");
        // The same from a daemon that gave its status is a fault.
        let answered = report(Some(&part), None, None, None);
        assert_eq!(answered["ok"], false, "{answered}");
        assert_eq!(answered["fix"], RELEASE_REPAIR);
    }
}
