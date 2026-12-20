//! `ouro-v2 doctor`'s report, and the lines it prints: is this agent working for the people who
//! talk to it?
//!
//! [`report`] is the one place the report is put together (the `doctor` command, chat's
//! `/doctor` and `doctor --fix` all use it). [`lines`] reads only the report's JSON, so a report
//! fetched from another machine prints the same lines: one per sense, one for the model lanes,
//! one per piece of stuck work, and one for the bundle. Each red line says what is broken and
//! who fixes it.

use ouro_daemon::{Daemon, imessage_health};
use ouro_mind::{Diagnostic, RepairActor, Severity};
use serde_json::{Value, json};

pub(crate) fn build_label(build: &Value) -> String {
    let version = build["version"].as_str().unwrap_or("unknown version");
    let commit = build["commit"].as_str().unwrap_or("unknown");
    let ancestry = match build["on_main"].as_bool() {
        Some(true) => "on origin/main at build",
        Some(false) => "not on origin/main at build",
        None => "origin/main ancestry unknown",
    };
    let dirty = if build["dirty"] == true {
        " + local changes"
    } else {
        ""
    };
    format!("{version} (commit {commit:.12}{dirty}; {ancestry})")
}

pub(crate) fn build_summary(data: &Value) -> String {
    let cli = &data["cli_engine"];
    if data["daemon_running"] != true {
        return format!("daemon stopped; CLI {}", build_label(cli));
    }
    let running = &data["engine"];
    let installed = &data["installed_engine"];
    let mut line = format!("daemon {}", build_label(running));
    if installed.is_null() {
        line.push_str("; installed build unknown");
    } else if installed != running {
        line.push_str(&format!("; installed {}", build_label(installed)));
    }
    if cli != running && cli != installed {
        line.push_str(&format!("; CLI {}", build_label(cli)));
    }
    line
}

const BUILD_CODE: &str = "daemon_build";

fn check_build(data: &mut Value) {
    let running = &data["engine"];
    let installed = &data["installed_engine"];
    let missing = data["missing_commits"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let release = |build: &Value| {
        build["version"]
            .as_str()
            .filter(|v| v.starts_with("v2-"))
            .and_then(crate::updater::parse_version)
    };
    let release_order = release(running)
        .zip(release(installed))
        .map(|(a, b)| a.cmp(&b));
    let behind =
        missing.contains(&installed["commit"]) || release_order == Some(std::cmp::Ordering::Less);
    let unknown = installed.is_object()
        && !behind
        && release_order != Some(std::cmp::Ordering::Greater)
        && data["installed_commit_in_daemon"] != true
        && (installed["commit"] != running["commit"] || installed["version"] != running["version"]);
    if data["daemon_running"] != true || (!behind && !unknown && running["on_main"] != false) {
        return;
    }
    let mut message = build_summary(data);
    if !missing.is_empty() {
        let commits = missing
            .iter()
            .take(4)
            .filter_map(Value::as_str)
            .map(|sha| format!("{sha:.12}"))
            .collect::<Vec<_>>()
            .join(", ");
        message.push_str(&format!("; daemon lacks {commits}"));
        if missing.len() > 4 {
            message.push_str(" and more (`ouro-v2 doctor --json` lists the known commits)");
        }
    } else if behind {
        message.push_str("; daemon is behind the installed release");
    }
    if unknown {
        message.push_str("; the recorded history can't tell which build is newer");
    }
    let repair = if behind && installed["on_main"] != false {
        "restart the daemon from the installed binary, then run `ouro-v2 doctor`"
    } else if unknown && running["on_main"] != false {
        "compare the commits in a full checkout before restarting: `git log --oneline <running>...<installed>`"
    } else {
        "run `ouro-v2 update --check --json`, install its data.latest_version with `ouro-v2 update --version <tag> --install-dir <daemon directory>`, then restart the daemon"
    };
    data["ok"] = json!(false);
    crate::doctor_fix::add_findings(
        data,
        &[Diagnostic::new(
            Severity::Error,
            BUILD_CODE,
            message,
            RepairActor::AgentRunnable,
            repair,
        )],
    );
}

/// Every finding a doctor report can hold, gathered: bundle, lanes and their live `/models`
/// offer, plugins, sandbox, launchd, the running build, each enabled sense and stuck work.
/// With `probe`, each model in each lane's chain is also called once, live, and each green
/// sense runs its own round trip ([`probe_senses`]).
pub(crate) fn report(daemon: &Daemon, agent: &str, probe: bool) -> Value {
    let mut data = daemon.doctor();
    let live = crate::live_client_for(daemon.bundle().root());
    data["daemon_running"] = json!(live.is_some());
    data["cli_engine"] = ouro_daemon::build::Build::current().info();
    let senses = live.as_ref().and_then(|(_, client)| {
        // A store error can stop /status while /health and /senses still answer.
        if let Ok(mut status) = client.status() {
            for field in [
                "engine",
                "installed_engine",
                "missing_commits",
                "installed_commit_in_daemon",
            ] {
                data[field] = status[field].take();
            }
            return Some(status["senses"].take());
        }
        if let Ok(health) = client.health() {
            data["engine"] = health["engine"].clone();
        }
        client.senses().ok()
    });
    imessage_health::extend_doctor(daemon, senses.as_ref(), &mut data);
    check_build(&mut data);
    crate::launchd_check::extend_doctor(agent, daemon.bundle().root(), &mut data);
    let unoffered = daemon.model_offer_diagnostics();
    if !unoffered.is_empty() {
        data["ok"] = json!(false);
    }
    crate::doctor_fix::add_findings(&mut data, &unoffered);
    let lane = |l: &ouro_mind::Lane| json!({"provider": l.provider, "model": l.model, "complete": l.is_complete()});
    let agent_cfg = &daemon.bundle().agent;
    data["lanes"] = json!({"outward": lane(&agent_cfg.outward), "inner": lane(&agent_cfg.inner)});
    if probe {
        let probes = daemon.probe_lane_models();
        let failed: Vec<_> = probes
            .iter()
            .filter_map(ouro_daemon::providers::lane_probe_diagnostic)
            .collect();
        if !failed.is_empty() {
            data["ok"] = json!(false);
        }
        crate::doctor_fix::add_findings(&mut data, &failed);
        data["probe"] = json!({"lanes": probes.iter().map(|p| json!({
            "lane": p.lane, "provider": p.provider, "model": p.model, "fallback": p.fallback,
            "answered_ms": p.answered.as_ref().ok(),
        })).collect::<Vec<_>>()});
        if let Some((_, client)) = live {
            probe_senses(&mut data, |id| client.ask_sense(id, "probe"));
        }
    }
    data
}

/// Asks each green sense for its live round trip (`sense.probe`; a Teams bot credential
/// refresh, for one) and adds the answer to its line; one that fails turns it red. A sense with
/// no round trip keeps its line as it was.
fn probe_senses(data: &mut Value, probe: impl Fn(&str) -> Result<Value, String>) {
    let Some(senses) = data["senses"].as_array_mut() else {
        return;
    };
    let mut failed = false;
    for s in senses.iter_mut().filter(|s| s["ok"] == json!(true)) {
        // A daemon too old to know `sense.probe`, or one that stopped, can't be asked.
        let Ok(answer) = probe(&text(&s["sense"])) else {
            continue;
        };
        if let Some(says) = answer["says"].as_str() {
            s["says"] = json!(format!("{}; {says}", text(&s["says"])));
        } else if answer["ok"] == json!(false) {
            failed = true;
            s["ok"] = json!(false);
            s["says"] = json!(format!(
                "its live round trip failed: {}",
                text(&answer["error"])
            ));
            s["code"] = json!("sense_probe_failed");
            s["fix"] = json!(
                "run `ouro-v2 doctor --fix`, which asks the sense to repair its own wiring; if it stays red, check the sense's credential (`ouro-v2 connect`) and its service's status"
            );
            s["actor"] = json!("agent-runnable");
        }
    }
    if failed {
        data["ok"] = json!(false);
    }
}

/// One printed line: an area (a sense, `lanes`, `work`, `imessage` or `bundle`), green or red,
/// what it says, and for red, the fix and who makes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    pub area: String,
    pub ok: bool,
    pub says: String,
    pub fix: Option<String>,
    pub actor: Option<String>,
}

impl Line {
    fn green(area: &str, says: impl Into<String>) -> Self {
        Self {
            area: area.into(),
            ok: true,
            says: says.into(),
            fix: None,
            actor: None,
        }
    }

    fn red(area: &str, d: &Value) -> Self {
        Self {
            area: area.into(),
            ok: false,
            says: text(&d["message"]),
            fix: d["repair"]
                .as_str()
                .filter(|r| !r.is_empty())
                .map(str::to_string),
            actor: d["actor"].as_str().map(str::to_string),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"area": self.area, "ok": self.ok, "says": self.says, "fix": self.fix, "actor": self.actor})
    }
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

const RUNTIME_CODES: [&str; 5] = [
    imessage_health::codes::TURN_STUCK,
    imessage_health::codes::TURN_FAILED_RECENTLY,
    imessage_health::codes::OUTBOUND_SEND_UNRESOLVED,
    imessage_health::codes::HABIT_FAILING_REPEATEDLY,
    imessage_health::codes::RUNTIME_STATE_UNREADABLE,
];

/// Lane findings that mean turns can't run on the lane as written.
const LANE_RED_CODES: [&str; 4] = [
    "model_not_offered",
    "lane_missing",
    "provider_model_missing",
    "lane_model_unanswered",
];

/// The report's lines, read from its JSON alone.
pub(crate) fn lines(data: &Value) -> Vec<Line> {
    let empty = Vec::new();
    let diagnostics = data["diagnostics"].as_array().unwrap_or(&empty);
    let finding = |d: &&Value| matches!(d["severity"].as_str(), Some("warning" | "error"));
    let sense_codes: Vec<&str> = data["senses"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter_map(|s| s["code"].as_str())
        .collect();
    let mut out = Vec::new();

    for s in data["senses"].as_array().unwrap_or(&empty) {
        let area = text(&s["sense"]);
        out.push(if s["ok"] == json!(true) {
            Line::green(&area, text(&s["says"]))
        } else {
            Line {
                area,
                ok: false,
                says: text(&s["says"]),
                fix: s["fix"].as_str().map(str::to_string),
                actor: s["actor"].as_str().map(str::to_string),
            }
        });
    }
    for d in diagnostics.iter().filter(finding) {
        if text(&d["code"]).starts_with("imessage_") {
            out.push(Line::red("imessage", d));
        }
    }

    let lane = |name: &str| {
        let l = &data["lanes"][name];
        format!("{name} {}/{}", text(&l["provider"]), text(&l["model"]))
    };
    // Red only when turns can't run on the lane as written; a lane option that falls back to its
    // default (`lane_option_invalid`) or an old key name is a note to tidy.
    let lane_red: Vec<&Value> = diagnostics
        .iter()
        .filter(finding)
        .filter(|d| {
            let code = text(&d["code"]);
            LANE_RED_CODES.contains(&code.as_str())
                || (d["severity"] == "error"
                    && (code.starts_with("lane_") || code.starts_with("provider_")))
        })
        .collect();
    let says_incomplete = lane_red.iter().any(|d| {
        matches!(
            d["code"].as_str(),
            Some("lane_missing" | "provider_model_missing")
        )
    });
    let incomplete = ["outward", "inner"]
        .into_iter()
        .filter(|l| data["lanes"][l]["complete"] == json!(false))
        .collect::<Vec<_>>();
    if lane_red.is_empty() && incomplete.is_empty() && data["lanes"].is_object() {
        let probed = data["probe"]["lanes"].as_array().map_or(0, |p| {
            p.iter()
                .map(|l| (text(&l["provider"]), text(&l["model"])))
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        });
        let live = match probed {
            0 => String::new(),
            1 => "; its model answered a live request".to_string(),
            n => format!("; all {n} models in the lanes' chains answered a live request"),
        };
        out.push(Line::green(
            "lanes",
            format!("{}, {}{live}", lane("outward"), lane("inner")),
        ));
    } else {
        out.extend(lane_red.iter().map(|d| Line::red("lanes", d)));
        for l in incomplete.into_iter().filter(|_| !says_incomplete) {
            out.push(Line {
                area: "lanes".into(),
                ok: false,
                says: format!("the {l} lane names no provider and model, so turns can't run"),
                fix: Some(format!(
                    "run `ouro-v2 use --lane {l} --provider <p> --model <m>`"
                )),
                actor: Some("agent-runnable".into()),
            });
        }
    }

    // A send with no receipt is already red on its sense's line; one problem, one red line.
    let sends_on_a_sense = sense_codes.contains(&"sense_sends_unconfirmed");
    let work: Vec<&Value> = diagnostics
        .iter()
        .filter(finding)
        .filter(|d| RUNTIME_CODES.contains(&d["code"].as_str().unwrap_or_default()))
        .filter(|d| !(sends_on_a_sense && d["code"] == "outbound_send_unresolved"))
        .collect();
    if work.is_empty() {
        out.push(Line::green("work", "nothing stuck"));
    }
    out.extend(work.iter().map(|d| Line::red("work", d)));

    let is_other = |d: &&Value| {
        let code = text(&d["code"]);
        !sense_codes.contains(&code.as_str())
            && code != BUILD_CODE
            && !code.starts_with("imessage_")
            && !RUNTIME_CODES.contains(&code.as_str())
            && code != "outbound_send_unresolved"
            && !lane_red.iter().any(|l| l["code"] == d["code"])
    };
    let errors: Vec<&Value> = diagnostics
        .iter()
        .filter(|d| d["severity"] == "error")
        .filter(is_other)
        .collect();
    let notes = diagnostics
        .iter()
        .filter(|d| d["severity"] == "warning")
        .filter(is_other)
        .count();
    let failing: Vec<String> = data["checks"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter(|c| c["ok"] == json!(false))
        .filter_map(|c| c["check"].as_str())
        .filter(|c| {
            !matches!(
                *c,
                "senses_answering"
                    | "runtime_self_healing"
                    | "outward_lane_complete"
                    | "inner_lane_complete"
            ) && !c.starts_with("imessage")
        })
        .map(str::to_string)
        .collect();
    if errors.is_empty() && failing.is_empty() {
        out.push(Line::green(
            "bundle",
            match notes {
                0 => "loads cleanly".to_string(),
                n => format!("loads; {n} note(s) to tidy (`ouro-v2 doctor --json` lists them)"),
            },
        ));
    }
    out.extend(errors.iter().map(|d| Line::red("bundle", d)));
    if errors.is_empty() && !failing.is_empty() {
        out.push(Line {
            area: "bundle".into(),
            ok: false,
            says: format!("failing check(s): {}", failing.join(", ")),
            fix: Some("run `ouro-v2 doctor --json` and repair what its diagnostics name".into()),
            actor: Some("agent-runnable".into()),
        });
    }
    if let Some(finding) = diagnostics.iter().find(|d| d["code"] == BUILD_CODE) {
        out.push(Line::red("build", finding));
    } else if data["cli_engine"].is_object() {
        out.push(Line::green("build", build_summary(data)));
    }
    out
}

/// `agent: all green` or `agent: N red`, then one line per [`Line`]:
/// `agent  area  green|red  says[. Fix (actor): fix]`, the columns padded to line up.
pub(crate) fn render(agent: &str, lines: &[Line]) -> Vec<String> {
    let red = lines.iter().filter(|l| !l.ok).count();
    let head = match red {
        0 => format!("{agent}: all green"),
        n => format!("{agent}: {n} red"),
    };
    let width = lines.iter().map(|l| l.area.len()).max().unwrap_or(0);
    let mut out = vec![head];
    out.extend(lines.iter().map(|l| format!("  {}", row(l, width))));
    out
}

/// One line's text: `area  green|red  says[. Fix (actor): fix]`, the area padded to `width`.
pub(crate) fn row(l: &Line, width: usize) -> String {
    let mut row = format!(
        "{:<width$}  {:<5}  {}",
        l.area,
        if l.ok { "green" } else { "red" },
        l.says.trim_end_matches('.')
    );
    if let Some(fix) = &l.fix {
        let actor = l.actor.as_deref().unwrap_or("agent-runnable");
        row.push_str(&format!(". Fix ({actor}): {fix}"));
    }
    row
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn data() -> Value {
        json!({
            "senses": [
                {"sense": "a2a", "ok": true, "says": "connected; last reply 2 min ago"},
                {"sense": "teams", "ok": false, "code": "sense_message_unanswered",
                 "says": "the latest message came in 16 min ago and has no reply; its turn is still running",
                 "fix": "read the turn", "actor": "agent-runnable"},
            ],
            "lanes": {
                "outward": {"provider": "github-copilot", "model": "claude-opus-5.5", "complete": true},
                "inner": {"provider": "github-copilot", "model": "claude-opus-5.5", "complete": true},
            },
            "checks": [{"check": "bundle_loads", "ok": true}, {"check": "senses_answering", "ok": false}],
            "diagnostics": [
                {"severity": "warning", "code": "sense_message_unanswered", "message": "teams: x", "actor": "agent-runnable", "repair": "r"},
                {"severity": "warning", "code": "agent_json_key_unread", "message": "m", "actor": "agent-runnable", "repair": "r"},
                {"severity": "info", "code": "skill_note", "message": "m", "actor": "agent-runnable", "repair": ""},
            ],
        })
    }

    #[test]
    fn doctor_orders_installed_release_tags_without_guessing_from_an_unrelated_cli() {
        let mut report = json!({
            "ok": true, "daemon_running": true,
            "engine": {"version": "v2-alpha.9"},
            "cli_engine": {"version": "v2-alpha.12", "on_main": false},
        });
        check_build(&mut report);
        assert_eq!(report["ok"], true);
        assert!(build_summary(&report).contains("commit unknown"));
        report["installed_engine"] = json!({"version": "v2-alpha.10"});
        check_build(&mut report);
        assert_eq!(report["ok"], false);
        let reds: Vec<_> = lines(&report).into_iter().filter(|l| !l.ok).collect();
        assert_eq!(reds.len(), 1);
        assert_eq!(reds[0].area, "build");
        assert!(reds[0].says.contains("behind the installed release"));
        assert!(reds[0].fix.as_deref().unwrap().contains("restart"));
    }

    #[test]
    fn a_main_daemon_can_lack_a_fix_even_if_the_version_has_not_changed() {
        let mut report = json!({
            "ok": true, "daemon_running": true,
            "engine": {"version": "0.1.0", "on_main": true, "commit": "before"},
            "installed_engine": {"version": "0.1.0", "on_main": true, "commit": "after"},
            "missing_commits": ["after"],
        });
        check_build(&mut report);
        assert_eq!(report["ok"], false);
        assert_eq!(report["summary"]["error"], 1);
        assert!(
            lines(&report)
                .iter()
                .any(|l| !l.ok && l.says.contains("daemon lacks after"))
        );
    }

    #[test]
    fn different_commits_outside_the_history_window_have_no_assumed_order() {
        let mut report = json!({
            "ok": true, "daemon_running": true,
            "engine": {"version": "0.1.0", "on_main": true, "commit": "local"},
            "installed_engine": {"version": "v2-alpha.20", "on_main": true, "commit": "release"},
            "missing_commits": [],
        });
        check_build(&mut report);
        assert_eq!(report["ok"], false);
        let message = report["diagnostics"][0]["message"].as_str().unwrap();
        assert!(message.contains("can't tell which build is newer"));
        assert!(!message.contains("daemon lacks"));
        assert!(!message.contains("behind the installed release"));
    }

    #[test]
    fn an_off_main_daemon_gets_an_explicit_release_install_even_for_a_local_version() {
        let mut report = json!({
            "ok": true, "daemon_running": true,
            "engine": {"version": "0.1.0", "on_main": false},
        });
        check_build(&mut report);
        let fix = report["diagnostics"][0]["repair"].as_str().unwrap();
        assert!(fix.contains("update --check --json") && fix.contains("update --version"));
    }

    #[test]
    fn one_line_per_sense_then_lanes_work_and_bundle() {
        let lines = lines(&data());
        let areas: Vec<&str> = lines.iter().map(|l| l.area.as_str()).collect();
        assert_eq!(areas, ["a2a", "teams", "lanes", "work", "bundle"]);
        let printed = render("ouroboros", &lines);
        assert_eq!(
            printed,
            [
                "ouroboros: 1 red",
                "  a2a     green  connected; last reply 2 min ago",
                "  teams   red    the latest message came in 16 min ago and has no reply; its turn is still running. Fix (agent-runnable): read the turn",
                "  lanes   green  outward github-copilot/claude-opus-5.5, inner github-copilot/claude-opus-5.5",
                "  work    green  nothing stuck",
                "  bundle  green  loads; 1 note(s) to tidy (`ouro-v2 doctor --json` lists them)",
            ]
        );
        assert_eq!(lines[1].to_json()["ok"], false);
    }

    #[test]
    fn lane_work_imessage_and_bundle_findings_are_red_lines() {
        let mut d = data();
        d["senses"] = json!([]);
        d["lanes"]["inner"]["complete"] = json!(false);
        d["checks"] = json!([{"check": "hooks_load", "ok": false}]);
        d["diagnostics"] = json!([
            {"severity": "warning", "code": "turn_stuck", "message": "2 turns stuck", "actor": "agent-runnable", "repair": "restart"},
            {"severity": "warning", "code": "imessage_send_failing", "message": "sends fail", "actor": "agent-runnable", "repair": "check BlueBubbles"},
        ]);
        let printed = render("slugger", &lines(&d));
        assert_eq!(printed[0], "slugger: 4 red");
        assert!(
            printed[1].starts_with(
                "  imessage  red    sends fail. Fix (agent-runnable): check BlueBubbles"
            )
        );
        assert!(printed[2].contains("the inner lane names no provider and model"));
        assert!(printed[3].starts_with("  work      red    2 turns stuck. Fix"));
        assert!(printed[4].contains("failing check(s): hooks_load"));

        d["checks"] = json!([]);
        d["diagnostics"] = json!([
            {"severity": "error", "code": "model_not_offered", "message": "m9 is not offered", "actor": "agent-runnable", "repair": "pick another"},
            {"severity": "error", "code": "launchd_job_missing", "message": "no launchd job", "actor": "agent-runnable", "repair": "install it"},
        ]);
        let printed = render("slugger", &lines(&d));
        assert_eq!(printed.len(), 5, "{printed:?}");
        assert!(printed[1].starts_with("  lanes   red    m9 is not offered"));
        assert!(printed[2].contains("the inner lane names no provider and model"));
        assert_eq!(printed[3], "  work    green  nothing stuck");
        assert!(printed[4].starts_with("  bundle  red    no launchd job"));
    }

    #[test]
    fn one_stuck_send_is_one_red_line_and_a_defaulted_lane_option_is_a_note() {
        let mut d = data();
        d["senses"] = json!([{"sense": "a2a", "ok": false, "code": "sense_sends_unconfirmed",
            "says": "1 reply was sent with no delivery receipt", "fix": "f", "actor": "agent-runnable"}]);
        d["checks"] = json!([]);
        d["diagnostics"] = json!([
            {"severity": "warning", "code": "sense_sends_unconfirmed", "message": "a2a: x"},
            {"severity": "warning", "code": "outbound_send_unresolved", "message": "1 send"},
            {"severity": "warning", "code": "lane_option_invalid", "message": "using default"},
        ]);
        let printed = render("a", &lines(&d));
        assert_eq!(printed[0], "a: 1 red", "{printed:?}");
        assert_eq!(printed[3], "  work    green  nothing stuck");
        assert_eq!(
            printed[4],
            "  bundle  green  loads; 1 note(s) to tidy (`ouro-v2 doctor --json` lists them)"
        );

        d["senses"] = json!([]);
        d["lanes"]["inner"]["complete"] = json!(false);
        d["diagnostics"] = json!([
            {"severity": "warning", "code": "lane_option_invalid", "message": "using default"},
        ]);
        let printed = render("a", &lines(&d));
        assert!(
            printed[1].contains("the inner lane names no provider and model"),
            "{printed:?}"
        );
        d["diagnostics"] = json!([
            {"severity": "error", "code": "lane_missing", "message": "inner lane is missing", "repair": "set it"},
        ]);
        let printed = render("a", &lines(&d));
        assert_eq!(
            printed.len(),
            4,
            "the incomplete lane is said once: {printed:?}"
        );
        assert!(printed[1].starts_with("  lanes   red    inner lane is missing"));
    }

    #[test]
    fn a_live_probe_says_the_chain_answered_or_names_the_model_that_did_not() {
        let mut d = data();
        d["senses"] = json!([]);
        d["probe"] = json!({"lanes": [
            {"lane": "outward", "provider": "p", "model": "a"},
            {"lane": "outward", "provider": "q", "model": "b", "fallback": true},
            {"lane": "inner", "provider": "p", "model": "a"},
        ]});
        let printed = render("a", &lines(&d));
        assert!(
            printed[1].ends_with("; all 2 models in the lanes' chains answered a live request"),
            "{printed:?}"
        );
        d["diagnostics"] = json!([{"severity": "error", "code": "lane_model_unanswered",
            "message": "the `outward` lane's fallback model `x/y` didn't answer", "repair": "r",
            "actor": "agent-runnable"}]);
        let printed = render("a", &lines(&d));
        assert!(
            printed[1].starts_with("  lanes   red    the `outward` lane's fallback model `x/y`")
        );
    }

    #[test]
    fn a_sense_probe_adds_what_it_proved_or_turns_the_line_red() {
        let mut d = data();
        d["senses"] = json!([
            {"sense": "teams", "ok": true, "says": "connected"},
            {"sense": "mail", "ok": true, "says": "connected"},
            {"sense": "a2a", "ok": true, "says": "connected"},
            {"sense": "voice", "ok": true, "says": "connected"},
            {"sense": "sms", "ok": false, "says": "disconnected"},
        ]);
        probe_senses(&mut d, |id| match id {
            "teams" => Ok(json!({"ok": true, "says": "bot credential refreshed OK"})),
            "mail" => Ok(json!({"ok": true, "says": null})),
            "voice" => Err("404 from an older daemon".into()),
            "a2a" => Ok(json!({"ok": false, "error": "relay refused"})),
            other => panic!("{other} is red; it isn't probed"),
        });
        let printed = render("a", &lines(&d));
        assert_eq!(
            printed[1],
            "  teams   green  connected; bot credential refreshed OK"
        );
        assert_eq!(printed[2], "  mail    green  connected");
        assert!(
            printed[3].starts_with("  a2a     red    its live round trip failed: relay refused. Fix (agent-runnable): run `ouro-v2 doctor --fix`, which asks the sense"),
            "{printed:?}"
        );
        assert_eq!(printed[4], "  voice   green  connected");
        assert_eq!(d["ok"], json!(false));
    }

    #[test]
    fn a_clean_bundle_reads_cleanly() {
        let mut d = data();
        d["senses"] = json!([]);
        d["diagnostics"] = json!([]);
        d["checks"] = json!([]);
        let printed = render("butler", &lines(&d));
        assert_eq!(printed[0], "butler: all green");
        assert_eq!(printed[3], "  bundle  green  loads cleanly");
    }
}
