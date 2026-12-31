//! `ouro-v2 doctor --all` and `--agent <name>` through the real binary, with a HOME of its own
//! holding `.ouro-cli/fleet.json`: a local agent read from its bundle, a v1 agent as one red line,
//! and a missing fleet file refused with what to write.

use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

fn doctor(home: &Path, args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .arg("doctor")
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("OURO_AGENT_HOME")
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.code().unwrap(), text)
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn all_checks_each_agent_where_it_lives() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let (code, text) = doctor(h, &["--all", "--json"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("fleet.json"), "{text}");

    let root = h.join("AgentBundles/here.ouro");
    write(
        &root.join("agent.json"),
        &json!({"name": "here", "outward": {"provider": "synthetic", "model": "m1"},
                "inner": {"provider": "synthetic", "model": "m1"},
                "senses": {"cli": {"enabled": true}}})
        .to_string(),
    );
    write(&root.join("psyche/SOUL.md"), "I answer.");
    write(
        &h.join(".ouro-cli/fleet.json"),
        r#"{"agents": [{"agent": "here"}, {"agent": "old", "ssh": "box", "engine": "v1"}]}"#,
    );

    let (code, text) = doctor(h, &["--all"]);
    assert_eq!(code, 3, "{text}");
    let lines: Vec<&str> = text.lines().collect();
    // `here` runs on this one machine alone, so its copies line is its one red line.
    assert_eq!(lines[0], "fleet: 2 of 2 agents red");
    assert!(
        lines.contains(&"  here  lanes    green  outward synthetic/m1, inner synthetic/m1"),
        "{text}"
    );
    let here_red: Vec<&&str> = lines
        .iter()
        .filter(|l| l.starts_with("  here  ") && l.contains("  red  "))
        .collect();
    assert_eq!(here_red.len(), 1, "{text}");
    assert!(
        here_red[0].starts_with("  here  copies   red    `sync` is off"),
        "{text}"
    );
    assert!(
        lines.contains(&"  old   senses   red    old runs v1 on box, so its senses aren't checked. Fix (agent-runnable): check the migration plan before moving old to v2"),
        "{text}"
    );

    let (_, text) = doctor(h, &["--all", "--json"]);
    let v: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(v["data"]["ok"], false);
    assert_eq!(v["data"]["agents"][0]["where"], "local");
    assert_eq!(v["data"]["agents"][1]["ok"], false);

    // --agent reaches a listed agent that lives elsewhere; a local one gets the ordinary doctor.
    let (code, text) = doctor(h, &["--agent", "old"]);
    assert_eq!(code, 3, "{text}");
    assert!(text.starts_with("fleet: 1 of 1 agents red"), "{text}");
    let (code, text) = doctor(h, &["--agent", "here"]);
    assert_eq!(code, 3, "{text}");
    assert!(text.starts_with("here: 1 red\n"), "{text}");
    assert!(text.contains("\n  copies   red    `sync` is off"), "{text}");

    // --all --fix runs each agent's own `doctor --fix`: here, this binary on the bundle, which
    // makes its safe repairs and reports the same lines.
    let (code, text) = doctor(h, &["--all", "--fix"]);
    assert_eq!(code, 3, "{text}");
    assert!(
        text.lines()
            .any(|l| l == "  here  lanes    green  outward synthetic/m1, inner synthetic/m1"),
        "{text}"
    );
    assert!(root.join("state/media").is_dir(), "the local fix ran");
    assert!(text.contains("created state/media"), "and says so: {text}");
}

#[cfg(unix)]
#[test]
fn all_reports_the_same_local_state_privacy_finding_as_plain_doctor() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let root = h.join("AgentBundles/here.ouro");
    write(
        &root.join("agent.json"),
        &json!({"name": "here", "outward": {"provider": "synthetic", "model": "m1"},
                "inner": {"provider": "synthetic", "model": "m1"},
                "senses": {"cli": {"enabled": true}}})
        .to_string(),
    );
    write(&root.join("psyche/SOUL.md"), "I answer.");
    for dir in ["state/sessions", "state"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::fs::set_permissions(root.join(dir), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write(
        &h.join(".ouro-cli/fleet.json"),
        r#"{"agents": [{"agent": "here"}]}"#,
    );

    let bundle = root.to_str().unwrap();
    let (_, plain) = doctor(h, &["--bundle", bundle, "--json"]);
    let plain: Value = serde_json::from_str(plain.trim()).unwrap();
    let plain_line = plain["data"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|line| line["area"] == "privacy")
        .expect("plain doctor reports open state/");
    assert_eq!(plain_line["ok"], false);

    let (_, fleet) = doctor(h, &["--all", "--json"]);
    let fleet: Value = serde_json::from_str(fleet.trim()).unwrap();
    let fleet_line = fleet["data"]["agents"][0]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|line| line["area"] == "privacy")
        .expect("fleet doctor reports open state/");
    assert_eq!(fleet_line["ok"], plain_line["ok"]);
    assert_eq!(fleet_line["says"], plain_line["says"]);

    // The line names the first open folder; the command it gives names the rest.
    let fix = fleet_line["fix"].as_str().unwrap();
    let command = fix
        .split('`')
        .find(|part| part.ends_with("--json"))
        .expect("the fix gives a command that names each open folder");
    let args: Vec<&str> = command
        .strip_prefix("ouro-v2 doctor ")
        .unwrap()
        .split_whitespace()
        .collect();
    let (_, each) = doctor(h, &args);
    let each: Value = serde_json::from_str(each.trim()).unwrap();
    for dir in ["state has mode", "state/sessions has mode"] {
        assert!(
            each["data"]["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["message"].as_str().unwrap().starts_with(dir)),
            "`{command}` leaves out {dir}: {each}"
        );
    }

    std::fs::set_permissions(root.join("state"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let (_, private) = doctor(h, &["--all", "--json"]);
    let private: Value = serde_json::from_str(private.trim()).unwrap();
    assert!(
        private["data"]["agents"][0]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .all(|line| line["area"] != "privacy"),
        "{private}"
    );
}

#[test]
fn a_fleet_owner_is_visible_without_hiding_the_finding_or_changing_its_fix() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    write(
        &h.join(".ouro-cli/fleet.json"),
        &json!({"agents":[{"agent":"old","ssh":"box","engine":"v1","doctor_owners":[{
            "area":"senses","problem":"old runs v1 on box, so its senses aren't checked",
            "ref":"ops/move-old","status":"open","until":"2099-01-01T00:00:00Z"
        }]}]})
        .to_string(),
    );
    let (code, text) = doctor(h, &["--all"]);
    assert_eq!(code, 3, "{text}");
    assert!(text.contains("senses  red"), "{text}");
    assert!(
        text.contains("Fix (agent-runnable): check the migration plan"),
        "{text}"
    );
    assert!(
        text.contains("Owner: ops/move-old (fleet: open until 2099-01-01"),
        "{text}"
    );
    let (code, text) = doctor(h, &["--all", "--json"]);
    assert_eq!(code, 3, "{text}");
    let out: Value = serde_json::from_str(&text).unwrap();
    let line = &out["data"]["agents"][0]["lines"][0];
    assert_eq!(line["ok"], false);
    assert_eq!(line["owner"]["ref"], "ops/move-old");
    assert_eq!(line["owner"]["status"], "open");
    assert_eq!(line["actor"], "agent-runnable");
}

#[test]
fn a_red_line_is_put_in_hand_by_its_area_and_stays_red() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let fleet = h.join(".ouro-cli/fleet.json");
    let listed = json!({"agents":[{"agent":"old","ssh":"box","engine":"v1"}]}).to_string();
    write(&fleet, &listed);
    let put = |area: &str, until: &str| {
        doctor(
            h,
            &[
                "--agent",
                "old",
                "--in-hand",
                area,
                "--owner",
                "ops/move-old",
                "--until",
                until,
            ],
        )
    };
    // Nothing is written for a line that isn't red, a day gone by, or an ask cut short.
    let (code, text) = put("mail", "2099-01-01T00:00Z");
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("senses: old runs v1 on box"), "{text}");
    assert_eq!(put("senses", "2020-01-01T00:00Z").0, 2);
    let (code, text) = put("senses", "2099-01-01T00:00+0\u{20ac}");
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("isn't a time still to come"), "{text}");
    let (code, text) = doctor(h, &["--agent", "old", "--in-hand", "senses"]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("needs `--owner`"), "{text}");
    // A peer that didn't answer has no line to put in hand, whatever is asked for.
    let (code, text) = doctor(
        h,
        &[
            "--agent",
            "pip",
            "--on",
            "nowhere.invalid",
            "--in-hand",
            "doctor",
            "--owner",
            "ops/pip",
            "--until",
            "2099-01-01T00:00Z",
        ],
    );
    assert_eq!(code, 2, "{text}");
    assert!(
        text.contains("nothing was written: couldn't reach pip"),
        "{text}"
    );
    assert_eq!(std::fs::read_to_string(&fleet).unwrap(), listed);

    let (code, text) = put("senses", "2099-01-01T00:00Z");
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains("in hand with ops/move-old until 2099-01-01"),
        "{text}"
    );
    assert!(
        text.contains("no reminders of it on this machine before then"),
        "{text}"
    );
    let (code, text) = doctor(h, &["--agent", "old"]);
    assert_eq!(code, 3, "{text}");
    assert!(text.contains("senses  red"), "{text}");
    assert!(
        text.contains("Owner: ops/move-old (fleet: open until 2099-01-01"),
        "{text}"
    );
}

/// A peer with the name of an agent here is listed beside it, and the name still means the one here.
#[test]
fn an_agent_with_a_copy_here_is_read_here_when_its_name_is_listed_elsewhere_too() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let list = |agents: Value| {
        let fleet = h.join(".ouro-cli/fleet.json");
        write(&fleet, &json!({ "agents": agents }).to_string());
        doctor(h, &["--agent", "pip"]).1
    };
    let away = json!({"agent": "pip", "ssh": "nowhere.invalid"});
    let text = list(json!([away]));
    assert!(
        text.contains("couldn't reach pip on nowhere.invalid"),
        "{text}"
    );
    let text = list(json!([away, {"agent": "pip"}]));
    assert!(!text.contains("nowhere.invalid"), "{text}");
}

/// The scheduled run: `--tell` names who hears the red lines, and with no daemon to hear them
/// nothing is recorded as told, so the next run tries again.
#[test]
fn tell_with_no_daemon_to_hear_it_records_nothing() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    write(
        &h.join(".ouro-cli/fleet.json"),
        r#"{"agents": [{"agent": "old", "ssh": "box", "engine": "v1"}]}"#,
    );
    let (code, text) = doctor(h, &["--all", "--tell", "old", "--json"]);
    assert_eq!(code, 3, "{text}");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["data"]["told"]["sent"], json!(false), "{text}");
    assert_eq!(
        v["data"]["told"]["error"],
        json!("old isn't a v2 agent on this machine in the fleet")
    );
    assert!(v["data"]["told"]["recorded"].is_null(), "{text}");
}

/// What the agent's daemon runs by itself: its own doctor, told to it once. A scheduled run over
/// the fleet that finds the same doesn't tell it again, nor does the next run of its own.
#[test]
fn an_agent_is_told_what_is_red_in_its_own_doctor_once_whoever_runs_it() {
    use ouro_daemon::{ControlConfig, ControlServer, Daemon, SyntheticModel};
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let root = h.join("AgentBundles/here.ouro");
    let lane = json!({"provider": "synthetic", "model": "m1"});
    write(
        &root.join("agent.json"),
        &json!({"name": "here", "outward": lane, "inner": lane,
                "senses": {"cli": {"enabled": true}}})
        .to_string(),
    );
    write(&root.join("psyche/SOUL.md"), "I answer.");
    write(
        &h.join(".ouro-cli/fleet.json"),
        r#"{"agents": [{"agent": "here"}]}"#,
    );
    let config = ControlConfig {
        write_descriptor: true,
        ..ControlConfig::default()
    };
    let daemon = std::sync::Arc::new(Daemon::open(&root).unwrap());
    let model = std::sync::Arc::new(SyntheticModel);
    let server = ControlServer::start(daemon, model, None, config).unwrap();

    let bundle = root.to_str().unwrap();
    let told = |args: &[&str]| {
        let (_, text) = doctor(h, &[args, &["--tell", "here", "--json"]].concat());
        let v: Value = serde_json::from_str(&text).unwrap();
        v["data"]["told"].clone()
    };
    let first = told(&["--bundle", bundle]);
    assert_eq!(first["sent"], true, "{first}");
    assert!(first["new_red"].as_u64().unwrap() >= 1, "{first}");
    assert!(ouro_daemon::senses::peers::doctor_said(&root).exists());
    for again in [&["--all"][..], &["--bundle", bundle]] {
        let did = told(again);
        assert_eq!(
            (&did["sent"], &did["new_red"]),
            (&json!(false), &json!(0)),
            "{did}"
        );
    }
    // Only a run that asked the models takes the place of the daemon's own.
    let probed = ouro_daemon::senses::peers::doctor_probed(&root);
    assert!(!probed.exists());
    for run in [&["--all", "--probe"][..], &["--bundle", bundle, "--probe"]] {
        let did = told(run);
        assert_eq!(did["recorded"], true, "{did}");
        assert!(probed.exists(), "{run:?}: {did}");
        std::fs::remove_file(&probed).unwrap();
    }
    drop(server);
}

/// The second look reads an agent as the first did, so a bundle that can't open stays red.
#[test]
fn a_bundle_that_cannot_open_is_told_by_the_scheduled_fix() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    write(&h.join("AgentBundles/here.ouro/agent.json"), "not JSON");
    write(
        &h.join(".ouro-cli/fleet.json"),
        r#"{"agents": [{"agent": "here"}]}"#,
    );
    let (_, text) = doctor(h, &["--all", "--fix", "--tell", "here", "--json"]);
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["data"]["told"]["new_red"], 1, "{text}");
    assert_eq!(v["data"]["told"]["error"], "here's daemon isn't running");
}

/// A Mac with only `ouro-v2` on it still learns whether the vault has a copy.
#[cfg(unix)]
#[test]
fn the_vault_is_read_with_no_ouro_or_node_here() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let email = "here@synthetic.invalid";
    let server = ouro_vault::stand_in::StandIn::start(email, "doctor fleet");
    let root = h.join("AgentBundles/here.ouro");
    let lane = json!({"provider": "github-copilot", "model": "m1"});
    write(
        &root.join("agent.json"),
        &json!({"name": "here", "outward": lane, "inner": lane,
                "vault": {"email": email, "serverUrl": server.url}})
        .to_string(),
    );
    write(&root.join("psyche/SOUL.md"), "I answer.");
    let custody = || {
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["doctor", "--probe", "--json", "--bundle"])
            .arg(&root)
            .env("HOME", h)
            .env("PATH", "/usr/bin:/bin")
            .env("OURO_VAULT_UNLOCK_STORE", "plaintext-file")
            .env_remove("OURO_AGENT_HOME")
            .output()
            .unwrap();
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        let found = said["data"]["diagnostics"].as_array().unwrap().clone();
        found
            .into_iter()
            .find(|f| f["code"].as_str().unwrap().starts_with("custody_provider_"))
            .unwrap()
    };

    let locked = custody();
    assert_eq!(locked["code"], "custody_provider_backup_unknown");
    let message = locked["message"].as_str().unwrap();
    assert!(message.contains("vault unlock"), "{message}");

    server.vault(h, "here");
    assert_eq!(custody()["code"], "custody_provider_not_backed_up");
}

#[test]
fn one_sense_is_only_checked_where_it_runs() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    write(
        &h.join(".ouro-cli/fleet.json"),
        r#"{"agents": [{"agent": "far", "ssh": "box"}, {"agent": "old", "engine": "v1"}]}"#,
    );
    for agent in ["far", "old"] {
        let (code, text) = doctor(h, &["--agent", agent, "--sense", "imessage"]);
        assert_eq!(code, 2, "{text}");
        assert!(
            text.contains("doesn't run on ouro-v2 on this machine"),
            "{text}"
        );
    }
    for other in [&["--all"][..], &["--fix"], &["--tell", "someone"]] {
        let (code, text) = doctor(h, &[&["--sense", "imessage"][..], other].concat());
        let other = other[0];
        assert_eq!(code, 2, "{text}");
        assert!(
            text.contains(&format!("can't be combined with `{other}`")),
            "{text}"
        );
    }
    for other in [&["--all"][..], &["--fix"], &["--tell", "someone"]] {
        let (code, text) = doctor(h, &[&["--moved"][..], other].concat());
        assert_eq!(code, 2, "{text}");
        assert!(text.contains("`--moved` can't be combined with"), "{text}");
    }
}

/// A run of the fleet's doctor with a `gh` of its own first on its `PATH`, which stands in for
/// GitHub: what it says about the newest mail probe, and when it can't be asked. Mail is blamed for
/// a failed probe only, and stays red for the agent until one passes.
#[cfg(unix)]
#[test]
fn github_that_cannot_be_asked_is_never_told_as_mail_being_down() {
    use ouro_daemon::{ControlConfig, ControlServer, Daemon, SyntheticModel};
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let root = h.join("AgentBundles/here.ouro");
    let lane = json!({"provider": "synthetic", "model": "m1"});
    write(
        &root.join("agent.json"),
        &json!({"name": "here", "outward": lane, "inner": lane,
                "senses": {"cli": {"enabled": true}}})
        .to_string(),
    );
    write(&root.join("psyche/SOUL.md"), "I answer.");
    write(
        &h.join(".ouro-cli/fleet.json"),
        &json!({"agents": [{"agent": "here"}], "infra": [
            {"name": "mail-mx", "github_run": "o/r/mx-probe.yml", "max_hours": 3,
             "fix": "inbound mail is probably down"}]})
        .to_string(),
    );
    let gh = h.join("tools/gh");
    let github = |script: &str| {
        write(&gh, &format!("#!/bin/sh\n{script}\n"));
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let ran = |conclusion: &str| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        // Ended a minute from now, so later than anything told in this test.
        let at = ouro_arc::format_iso8601_utc(now.unwrap().as_millis() as u64 + 60_000);
        let run = json!({"conclusion": conclusion, "created_at": at, "updated_at": at,
            "html_url": "https://run"});
        github(&format!("echo '{run}'"));
    };
    let config = ControlConfig {
        write_descriptor: true,
        ..ControlConfig::default()
    };
    let daemon = std::sync::Arc::new(Daemon::open(&root).unwrap());
    let model = std::sync::Arc::new(SyntheticModel);
    let server = ControlServer::start(daemon, model, None, config).unwrap();

    let mut path = vec![h.join("tools")];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(path).unwrap();
    let doctor = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["doctor", "--all"])
            .args(args)
            .env("HOME", h)
            .env("PATH", &path)
            .env_remove("OURO_AGENT_HOME")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    // The line a person reads, then what the agent was told.
    let look = || {
        let text = doctor(&[]);
        let line = text.lines().find(|l| l.contains("mail-mx")).unwrap();
        println!("{line}");
        let outcome: Value = serde_json::from_str(&doctor(&["--tell", "here", "--json"])).unwrap();
        let told = &outcome["data"]["told"];
        assert_eq!(told["error"], Value::Null, "{told}");
        (
            line.to_string(),
            told["new_red"].clone(),
            told["cleared"].clone(),
        )
    };
    let limited = "echo 'gh: API rate limit exceeded for user ID 1. If you reach out to GitHub Support for help, please include the request ID. (HTTP 403)' >&2; exit 1";

    ran("success");
    let (line, ..) = look();
    assert!(
        line.contains("green") && line.ends_with("succeeded"),
        "{line}"
    );
    for refused in [limited, "echo 'gh: HTTP 503' >&2; exit 1"] {
        github(refused);
        let (line, new_red, cleared) = look();
        assert!(line.contains("unproven  couldn't check: GitHub"), "{line}");
        assert!(!line.contains("mail is probably down"), "{line}");
        assert_eq!((new_red, cleared), (json!(0), json!(0)));
    }
    ran("failure");
    let (line, new_red, _) = look();
    assert!(line.ends_with("inbound mail is probably down"), "{line}");
    assert_eq!(new_red, 1);
    github(limited);
    let (line, new_red, cleared) = look();
    assert!(
        line.contains("red") && line.contains("; since then couldn't check"),
        "{line}"
    );
    assert_eq!((new_red, cleared), (json!(0), json!(0)));
    ran("success");
    let (_, new_red, cleared) = look();
    assert_eq!((new_red, cleared), (json!(0), json!(0)));
    // Green for three hours.
    let path = root.join("state/doctor-said.json");
    let mut said: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for told in said.as_object_mut().unwrap().values_mut() {
        if let Some(green) = told["green_ms"].as_u64() {
            told["green_ms"] = json!(green - 3 * 3_600_000);
        }
    }
    write(&path, &said.to_string());
    let (_, new_red, cleared) = look();
    assert_eq!((new_red, cleared), (json!(0), json!(1)));
    drop(server);
}

#[test]
fn progress_says_each_check_with_what_was_found_before_it() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("AgentBundles/here.ouro");
    let lane = json!({"provider": "synthetic", "model": "m1"});
    let agent = json!({"name": "here", "outward": lane, "inner": lane,
        "senses": {"teams": {"enabled": true}}});
    write(&root.join("agent.json"), &agent.to_string());
    let bundle = root.to_str().unwrap();
    let progress = |args: &[&str]| -> Vec<Value> {
        let text = doctor(home.path(), &[&["--bundle", bundle], args].concat()).1;
        let lines = text.lines().filter_map(|l| serde_json::from_str(l).ok());
        lines
            .filter(|v: &Value| v["checking"].is_string())
            .collect()
    };
    assert_eq!(progress(&[]), Vec::<Value>::new());
    let said = progress(&["--progress"]);
    assert_eq!(said[0]["checking"], "whether its bundle opens");
    let last = said.last().unwrap();
    assert_eq!(last["found"]["lanes"]["inner"]["model"], "m1", "{last}");
    // No daemon runs here to ask Teams, and its step is said all the same.
    let said = progress(&["--progress", "--probe"]);
    let teams = |v: &Value| v["checking"] == "that its teams sense answers";
    assert!(said.iter().any(teams), "{said:?}");
}

#[test]
fn a_repair_is_said_before_the_bundle_is_read_again() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("AgentBundles/here.ouro");
    let lane = json!({"provider": "synthetic", "model": "m1"});
    let agent = json!({"name": "here", "outward": lane, "inner": lane});
    write(&root.join("agent.json"), &agent.to_string());
    let args = ["--bundle", root.to_str().unwrap(), "--progress", "--fix"];
    let text = doctor(home.path(), &args).1;
    let mut lines = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok());
    let last = lines
        .rfind(|v| v["checking"] == "what else it can repair")
        .unwrap();
    let said = last["repaired"].as_array().unwrap();
    let made = |r: &Value| r.as_str().unwrap().starts_with("created state/media");
    assert!(said.iter().any(made), "{last}");
}

#[cfg(unix)]
#[test]
fn state_others_can_read_is_said_before_the_checks_that_can_run_out_of_time() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("AgentBundles/here.ouro");
    let lane = json!({"provider": "synthetic", "model": "m1"});
    let agent = json!({"name": "here", "outward": lane, "inner": lane});
    write(&root.join("agent.json"), &agent.to_string());
    // A linked folder is never repaired, so `--fix` has it to say too.
    let shared = home.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::os::unix::fs::symlink(&shared, root.join("state/session-media")).unwrap();
    for more in [&["--progress"][..], &["--progress", "--fix"]] {
        let args = [&["--bundle", root.to_str().unwrap()], more].concat();
        let text = doctor(home.path(), &args).1;
        let lines: Vec<Value> = text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        // Before the report exists, and in it.
        for (check, at) in [
            ("its running daemon", "/scanned"),
            ("its launchd job", "/found/diagnostics"),
        ] {
            let line = lines.iter().find(|v| v["checking"] == check).unwrap();
            let said = line.pointer(at).and_then(Value::as_array).unwrap();
            // `state` itself can be loose too, so look through every finding of this kind.
            let linked = said.iter().any(|d| {
                d["code"] == "state_permissions_loose"
                    && d["message"].as_str().unwrap().contains("session-media")
            });
            assert!(linked, "{more:?}: {line}");
        }
    }
}
