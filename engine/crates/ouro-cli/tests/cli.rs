use crate::patience::PATIENCE;
use ouro_cli::{
    AgentResolveError, EXIT_DONE, EXIT_FINDINGS, EXIT_REFUSED, EXIT_USAGE, Output, cli_version,
    resolve_agent_bundle, run,
};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn bundle(dir: &Path, provider: &str) -> PathBuf {
    let root = dir.join("synthetic.ouro");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "synthetic",
            "humanFacing": {"provider": provider, "model": "m1"},
            "agentFacing": {"provider": provider, "model": "m1"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "I keep promises.");
    write(
        &root,
        "arc/obligations/obl-1.json",
        &json!({"id": "obl-1", "status": "pending", "title": "Reply"}).to_string(),
    );
    root
}

fn call(args: &[&str]) -> Output {
    call_with(args, "")
}

fn call_with(args: &[&str], stdin: &str) -> Output {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    run(&args, &mut Cursor::new(stdin.as_bytes().to_vec()))
}

fn json_of(out: &Output) -> Value {
    let text = if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    };
    serde_json::from_str(text.trim()).unwrap()
}

#[cfg(windows)]
#[test]
#[ignore = "changes a disposable AppContainer profile on the Windows CI runner"]
fn windows_shell_doctor() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let path = root.to_str().unwrap();
    let change = |verb: &str| {
        call(&[
            "doctor",
            "--bundle",
            path,
            "--windows-shell",
            verb,
            "--json",
        ])
    };
    assert_eq!(
        call(&["doctor", "--windows-shell", "install"]).exit,
        EXIT_USAGE
    );
    let installed = change("install");
    let during = call(&["doctor", "--bundle", path, "--json"]);
    let turn = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args([
            "run-turn",
            "--synthetic",
            "--bundle",
            path,
            "--session",
            "confined",
            "--message",
            r#"/tool shell {"command":"echo default-turn"}"#,
            "--json",
        ])
        .output();
    let removed = change("uninstall");
    let after = call(&["doctor", "--bundle", path, "--json"]);
    let plain = call(&["doctor", "--bundle", path]);
    assert!(
        plain
            .stdout
            .contains("AppContainer profile missing, bundle access entry missing"),
        "{}",
        plain.stdout
    );
    assert_eq!(installed.exit, EXIT_DONE, "{}", installed.stderr);
    assert_eq!(removed.exit, EXIT_DONE, "{}", removed.stderr);
    let turn = turn.unwrap();
    assert!(turn.status.success(), "{turn:?}");
    let history: Vec<Value> = serde_json::from_slice(
        &std::fs::read(root.join("state/sessions/confined.history.json")).unwrap(),
    )
    .unwrap();
    let result = history
        .iter()
        .flat_map(|msg| msg["content"].as_array().into_iter().flatten())
        .find(|block| block["type"] == "tool_result")
        .unwrap();
    let body: Value = serde_json::from_str(ouro_core::outside::unmarked(
        result["content"].as_str().unwrap(),
    ))
    .unwrap_or_else(|_| panic!("{result}"));
    assert_eq!(body["stdout"].as_str().unwrap().trim(), "default-turn");
    assert!(
        body["sandbox"].as_str().unwrap().starts_with("windows:"),
        "{body}"
    );
    for (out, expected) in [(during, true), (after, false)] {
        let data = &json_of(&out)["data"];
        let status = &data["sandbox"]["windows"];
        assert_eq!(status["entry"], expected, "{status}");
        assert_eq!(status["profile"], expected, "{status}");
        let line = data["lines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["area"] == "shell");
        if !expected {
            assert!(line.is_none(), "{line:?}");
            continue;
        }
        let line = line.unwrap();
        let says = line["says"].as_str().unwrap();
        assert_eq!(line["ok"], expected, "{line}");
        assert_eq!(line["unread"], false, "{line}");
        assert!(
            says.contains("profile present") && says.contains("entry present"),
            "{line}"
        );
    }
}

/// A home of its own and no `secret-tool`: what a new person's Linux server or WSL has.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_machine_with_no_keyring_keeps_a_key_and_a_fresh_process_finds_it() {
    let home = tempfile::tempdir().unwrap();
    let root = bundle(home.path(), "anthropic");
    let b = root.to_str().unwrap();
    let ouro = |args: &[&str], stdin: &str| {
        let key = home.path().join("key");
        std::fs::write(&key, stdin).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(args)
            .arg("--json")
            .env("HOME", home.path())
            .env("PATH", home.path())
            .stdin(std::fs::File::open(key).unwrap())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(!text.contains("sk-made-up"), "{text}");
        text
    };
    let auth = ["auth", "--provider", "anthropic"];
    let sealed = home.path().join(".ouro-cli/vault-unlock-sealed");
    let files = || std::fs::read_dir(&sealed).unwrap().count();

    let can = ouro(&[&auth[..], &["--can-keep"]].concat(), "");
    assert!(can.contains("sealed-file"), "{can}");
    assert_eq!(files(), 0, "the made-up one is gone again");

    let on = [&auth[..], &["--bundle", b]].concat();
    let stored = ouro(&[&on[..], &["--credential-stdin"]].concat(), "sk-made-up");
    assert!(stored.contains("sealed to this machine"), "{stored}");
    let checked = ouro(&[&on[..], &["--check"]].concat(), "");
    assert!(checked.contains("sealed-file"), "{checked}");
    ouro(&[&on[..], &["--delete"]].concat(), "");
    assert_eq!(files(), 0);

    ouro(&[&on[..], &["--credential-stdin"]].concat(), "sk-made-up");
    let file = std::fs::read_dir(&sealed).unwrap().next().unwrap();
    std::fs::write(file.unwrap().path(), "{}").unwrap();
    let checked = ouro(&[&on[..], &["--check"]].concat(), "");
    assert!(checked.contains("can't be read"), "{checked}");
}

#[test]
fn help_json_describes_every_command_with_flags_effects_and_refusals() {
    let out = call(&["help", "--json"]);
    assert_eq!(out.exit, EXIT_DONE);
    let v = json_of(&out);
    assert_eq!(v["tool"], "ouro-v2");
    let commands = v["commands"].as_array().unwrap();
    let names: Vec<&str> = commands
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    for expected in [
        "status",
        "up",
        "down",
        "doctor",
        "auth",
        "bundle inspect",
        "migrate-arc",
        "senses",
        "approvals",
        "mcp-serve",
        "acp-serve",
        "hatch",
        "run-turn",
        "time-turns",
        "help",
    ] {
        assert!(names.contains(&expected), "{expected}");
    }
    let run_turn = commands.iter().find(|c| c["name"] == "run-turn").unwrap();
    assert_eq!(run_turn["effect"], "private");
    assert!(
        run_turn["refusals"]
            .as_array()
            .unwrap()
            .contains(&json!("bundle_not_ready"))
    );
    assert_eq!(call(&[]).exit, EXIT_DONE, "no arguments shows help");
    assert_eq!(json_of(&call(&["--help", "--json"]))["tool"], "ouro-v2");
}

/// macOS's `security` prints the record of the item it removes.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn removing_a_credential_prints_only_our_own_answer_and_says_when_it_was_refused() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let root = bundle(home, "anthropic");
    let path = format!("{}/bin:{}", home.display(), std::env::var("PATH").unwrap());
    // `secret-tool search` lists nothing and succeeds, as does the `clear` before it.
    let none = if cfg!(target_os = "macos") { 44 } else { 0 };
    let not_there = format!("exit {none}");
    let removed = "echo 'keychain: \"login\"'; echo 'password has been deleted.' >&2";
    let refused = "echo 'made-up refusal' >&2; exit 1";
    let missing = "missing";
    for (remove, look) in [
        (removed, not_there.as_str()),
        (not_there.as_str(), not_there.as_str()),
        (refused, refused),
        ("exit 1", "echo 'label = a locked item'"),
        ("exit 1", "exit 2"),
        ("exit 1", "kill -TERM $$"),
        (missing, missing),
    ] {
        for tool in ["security", "secret-tool"] {
            let rel = format!("bin/{tool}");
            write(
                home,
                &rel,
                &format!(
                    "#!/bin/sh\ncase \"$1\" in\n\
                     delete-generic-password|clear) echo x >> \"$HOME/asked\"; {remove};;\n\
                     lookup) exit 1;;\n\
                     *) {look};;\n\
                     esac\n"
                ),
            );
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(home.join(rel), mode).unwrap();
        }
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["auth", "--provider", "anthropic", "--delete", "--json"])
            .arg("--bundle")
            .arg(&root)
            .env("HOME", home)
            .env(
                "PATH",
                if remove == missing {
                    home.join("missing").display().to_string()
                } else {
                    path.clone()
                },
            )
            .env_remove("OURO_AGENT_HOME")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        if remove == missing {
            assert!(!home.join("asked").exists());
        } else {
            std::fs::remove_file(home.join("asked")).unwrap();
        }
        let answer: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
        assert!(out.stderr.is_empty(), "{out:?}");
        let why = answer["error"]["problem"].as_str().unwrap_or_default();
        if remove == removed || remove == not_there && look == not_there {
            assert!(out.status.success(), "{out:?}");
            assert_eq!(answer["data"]["deleted"], true, "{answer}");
        } else {
            assert!(!out.status.success(), "{out:?}");
            assert_ne!(answer["data"]["deleted"], true, "{answer}");
            if remove == refused {
                assert!(why.contains("made-up refusal"), "{answer}");
            } else if remove == missing {
                assert!(why.contains("tool didn't start"), "{answer}");
            } else {
                assert!(why.contains("may be locked"), "{answer}");
            }
        }
    }
}

#[test]
fn help_for_one_command_shows_what_it_takes() {
    let up = call(&["up", "--help"]);
    assert_eq!(up.exit, EXIT_DONE);
    assert!(up.stdout.contains("Usage: ouro-v2 up "), "{}", up.stdout);
    assert!(
        up.stdout
            .contains("  --synthetic\n      Use the offline synthetic model"),
        "{}",
        up.stdout
    );
    assert!(!up.stdout.contains("migrate-arc"), "{}", up.stdout);
    for same in [["help", "up"], ["-h", "up"]] {
        assert_eq!(call(&same).stdout, up.stdout);
    }
    // Flags already typed don't get in the way, and nothing runs.
    let typed = call(&["up", "--bundle", "/nowhere.ouro", "--help"]);
    assert_eq!(typed.stdout, up.stdout);
    assert_eq!(json_of(&call(&["up", "--help", "--json"]))["name"], "up");

    // A word that only begins commands lists those.
    let bundle = call(&["bundle", "--help"]).stdout;
    assert!(bundle.contains("bundle inspect"), "{bundle}");
    assert!(!bundle.contains("migrate-arc"), "{bundle}");

    let wrong = call(&["stauts", "--help", "--json"]);
    assert_eq!(wrong.exit, EXIT_USAGE);
    let fix = json_of(&wrong)["error"]["fix"].to_string();
    assert!(fix.contains("ouro-v2 status"), "{fix}");
}

#[test]
fn status_waits_for_a_stopped_daemon_to_let_go_of_its_database() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let b = root.to_str().unwrap();
    assert_eq!(call(&["migrate-arc", "--bundle", b]).exit, EXIT_DONE);
    let closing = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
    closing
        .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; DELETE FROM cares;")
        .unwrap();
    let locked = call(&["status", "--bundle", b]);
    assert!(locked.stderr.contains("locked"), "{}", locked.stderr);
    let letting_go = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(closing);
    });
    let status = call(&["status", "--bundle", b]);
    letting_go.join().unwrap();
    assert_eq!(status.exit, EXIT_DONE, "{}", status.stderr);
}

#[test]
fn usage_errors_name_the_valid_choices_and_exit_2() {
    let out = call(&["frobnicate", "--json"]);
    assert_eq!(out.exit, EXIT_USAGE);
    let v = json_of(&out);
    assert_eq!(v["error"]["code"], "usage");
    assert!(
        v["error"]["valid"]
            .as_array()
            .unwrap()
            .contains(&json!("status"))
    );

    let out = call(&["status", "--bogus", "--json"]);
    assert_eq!(out.exit, EXIT_USAGE);
    assert!(
        json_of(&out)["error"]["valid"]
            .as_array()
            .unwrap()
            .contains(&json!("--bundle"))
    );

    assert_eq!(call(&["run-turn", "--json"]).exit, EXIT_USAGE);
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let sideways = call(&[
        "run-turn",
        "--bundle",
        root.to_str().unwrap(),
        "--lane",
        "sideways",
        "--message",
        "x",
        "--json",
    ]);
    assert_eq!(sideways.exit, EXIT_USAGE);
}

#[test]
fn each_command_has_focused_help_from_its_catalog() {
    let catalog = ouro_cli::help_json();
    for command in catalog["commands"].as_array().unwrap() {
        let name = command["name"].as_str().unwrap();
        // `help --help` lists every command.
        if name == "help" {
            continue;
        }
        let mut words: Vec<&str> = name.split_whitespace().collect();
        words.push("--help");
        let out = call(&words);
        assert_eq!(out.exit, EXIT_DONE, "{name}");
        let mut help_words = vec!["help"];
        help_words.extend(name.split_whitespace());
        assert_eq!(call(&help_words), out, "{name}");
        assert!(
            out.stdout.contains(command["usage"].as_str().unwrap()),
            "{name}: {}",
            out.stdout
        );
        assert!(
            out.stdout.contains(command["example"].as_str().unwrap()),
            "{name}"
        );
        for flag in command["flags"].as_array().unwrap() {
            assert!(
                out.stdout.contains(flag["name"].as_str().unwrap()),
                "{name}: {flag}"
            );
        }
        words.push("--json");
        let help = json_of(&call(&words));
        assert_eq!(help["name"], name);
    }
    let help = call(&["friction", "add", "--help"]);
    assert!(help.stdout.contains("local"));
    assert!(help.stdout.contains("maintainer"));
    let group = call(&["friction", "--help"]);
    assert!(group.stdout.contains("friction add"));
    assert!(group.stdout.contains("maintainer"));
    assert_eq!(call(&["not-a-command", "--help"]).exit, EXIT_USAGE);
    assert_eq!(
        json_of(&call(&["promises", "-h", "--json"]))["name"],
        "obligations"
    );
}

#[test]
fn refusals_offer_help_for_the_command() {
    for (args, name) in [
        (&["friction", "add"][..], "friction add"),
        (&["sessions", "--unknown"], "sessions"),
        (&["sessions", "one", "two"], "sessions"),
    ] {
        let mut json_args = args.to_vec();
        json_args.push("--json");
        let result = json_of(&call(&json_args));
        let command = format!("ouro-v2 {name} --help");
        assert!(result["error"]["fix"].as_str().unwrap().contains(&command));
        assert!(
            !result["error"]["fix"]
                .as_str()
                .unwrap()
                .contains("help --json")
        );
        assert_eq!(result["next"][0]["command"], command);
        assert!(call(args).stderr.contains(&command));
    }
}

#[test]
fn a_missing_bundle_is_refused_with_a_repair_the_agent_can_run() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.ouro");
    let out = call(&["status", "--bundle", missing.to_str().unwrap(), "--json"]);
    assert_eq!(out.exit, EXIT_REFUSED);
    let v = json_of(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "bundle_unreadable");
    assert_eq!(v["error"]["repair"]["actor"], "agent-runnable");
}

#[test]
fn status_doctor_inspect_and_migrate_work_against_a_synthetic_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let b = root.to_str().unwrap();

    let status = json_of(&call(&["status", "--bundle", b, "--json"]));
    assert_eq!(status["data"]["ready"], true);
    assert_eq!(status["data"]["state"]["db_present"], false);

    // An agent on one machine: its one finding is its copies, since `sync` is off.
    let doctor = call(&["doctor", "--bundle", b, "--json"]);
    assert_eq!(doctor.exit, EXIT_FINDINGS);
    let lines = json_of(&doctor)["data"]["lines"].clone();
    let red: Vec<&Value> = lines
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["ok"] == false)
        .collect();
    assert_eq!(red.len(), 1, "{lines}");
    assert_eq!(red[0]["area"], "copies");
    assert!(
        red[0]["says"]
            .as_str()
            .unwrap()
            .starts_with("`sync` is off"),
        "{lines}"
    );

    let inspect = json_of(&call(&["bundle", "inspect", "--bundle", b, "--json"]));
    assert_eq!(inspect["data"]["agent"], "synthetic");

    let migrate = json_of(&call(&["migrate-arc", "--bundle", b, "--json"]));
    assert_eq!(migrate["data"]["counts"]["obligations"], 1);
    let after = json_of(&call(&["status", "--bundle", b, "--json"]));
    assert_eq!(after["data"]["state"]["records"]["obligations"], 1);

    let text = call(&["status", "--bundle", b]);
    let mut lines = text.stdout.lines();
    assert_eq!(lines.next(), Some("agent synthetic: stopped"));
    let start = lines.next().unwrap();
    assert!(
        start.starts_with("  start it: `ouro-v2 up --bundle "),
        "{start}"
    );
    assert_eq!(after["data"]["status"], "stopped");
    let next: Vec<&str> = after["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["command"].as_str().unwrap())
        .collect();
    assert!(
        next.iter().any(|c| c.starts_with("ouro-v2 up ")),
        "{next:?}"
    );
}

#[cfg(unix)]
#[test]
fn doctor_shows_whether_a_manual_install_is_behind_without_changing_it() {
    use std::os::unix::fs::PermissionsExt;
    use tiny_http::{Response, Server};

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let root = bundle(home, "synthetic");
    let agent = root.join("agent.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&agent).unwrap()).unwrap();
    config["autoUpdate"] = json!(false);
    write(&root, "agent.json", &config.to_string());

    // The agent's install, not the source build invoking doctor, is on an older alpha.
    let server = Server::http("127.0.0.1:0").unwrap();
    write(
        &root,
        "state/daemon.json",
        &json!({"pid": std::process::id(), "addr": server.server_addr().to_string(),
            "agent":"synthetic", "started_at_ms":0, "token":"fixture"})
        .to_string(),
    );
    let build = json!({"version":"v2-alpha.120", "commit":"abc", "on_main":true});
    let status = json!({"ok":true, "engine":build, "installed_engine":build}).to_string();
    write(
        home,
        "gh",
        r#"#!/bin/sh
case "$*" in
  'api --hostname github.com /repos/ourostack/ouroboros/git/matching-refs/tags/v2-')
    printf '%s\n' "$REFS" ;;
  'api --hostname github.com /repos/ourostack/ouroboros/releases/tags/v2-2.2.0')
    echo '{"status":"404"}'; exit 1 ;;
  'api --hostname github.com /repos/ourostack/ouroboros/releases/tags/v2-2.1.0')
    echo '{"tag_name":"v2-2.1.0","draft":true}' ;;
  'api --hostname github.com /repos/ourostack/ouroboros/releases/tags/v2-2.0.0')
    echo '{"tag_name":"v2-2.0.0","published_at":"2026-12-27T09:48:00Z"}' ;;
  'api --hostname github.com /repos/ourostack/ouroboros/releases/tags/v2-alpha.121')
    echo '{"tag_name":"v2-alpha.121"}' ;;
  'api --hostname github.com /repos/ourostack/ouroboros/releases/tags/v2-alpha.120')
    printf '%s\n' "$INSTALLED" ;;
  'api --hostname github.com /repos/ourostack/ouroboros/releases/tags/v2-alpha.99')
    echo '{"tag_name":"v2-alpha.99"}' ;;
  *) exit 2 ;;
esac
"#,
    );
    std::fs::set_permissions(home.join("gh"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let state = home.join(".ouro-cli/auto-update.json");
    let doctor = |tags: &[&str], json: bool| {
        let before = state
            .try_exists()
            .unwrap()
            .then(|| std::fs::read(&state).unwrap());
        let refs: Vec<_> = tags
            .iter()
            .map(|tag| json!({"ref": format!("refs/tags/{tag}")}))
            .collect();
        let notes = if tags == ["v2-alpha.120", "v2-alpha.99"] {
            "> **Bad release.** Works on v2-alpha.99. Case: a message is lost"
        } else {
            ""
        };
        let installed = json!({"tag_name": "v2-alpha.120", "body": notes});
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
        cmd.env_clear()
            .current_dir(home)
            .env("HOME", home)
            .env("PATH", home)
            .env("REFS", json!(refs).to_string())
            .env("INSTALLED", installed.to_string())
            .args(["doctor", "--bundle"])
            .arg(&root);
        if json {
            cmd.arg("--json");
        }
        let out = std::thread::scope(|scope| {
            scope.spawn(|| {
                for request in server.incoming_requests() {
                    request.respond(Response::from_string(&status)).unwrap();
                }
            });
            let out = cmd.output();
            server.unblock();
            out.unwrap()
        });
        assert_eq!(std::fs::read_to_string(&agent).unwrap(), config.to_string());
        match before {
            Some(bytes) => assert_eq!(std::fs::read(&state).unwrap(), bytes),
            None => assert!(!state.try_exists().unwrap()),
        }
        String::from_utf8([out.stdout, out.stderr].concat()).unwrap()
    };
    // GitHub's release list can miss the newest release. Only the tag lookup is available.
    let cases: &[(&[&str], &str, &str)] = &[
        (
            &["v2-alpha.121", "v2-2.0.0", "v2-2.2.0", "v2-2.1.0"],
            "unproven",
            "v2-alpha.120 is behind; v2-2.0.0 has been available since 2026-12-27T09:48:00Z",
        ),
        (
            &["v2-alpha.121"],
            "unproven",
            "v2-alpha.121 is available (publication date unknown)",
        ),
        (&["v2-alpha.120"], "green", "v2-alpha.120 is current"),
        (
            &["v2-alpha.99"],
            "green",
            "newer than the latest published release, v2-alpha.99",
        ),
        (
            &["v2-alpha.120", "v2-alpha.99"],
            "unproven",
            "v2-alpha.120 is marked bad on GitHub (a message is lost; it works on v2-alpha.99); `ouro-v2 update` goes back to v2-alpha.99",
        ),
        (&[], "unproven", "couldn't check GitHub"),
        // A failed lookup of the newest tag must not let the older one prove we're current.
        (
            &["v2-alpha.120", "v2-2.0.1"],
            "unproven",
            "couldn't check GitHub",
        ),
        (&["v2-dryrun"], "unproven", "couldn't check GitHub"),
    ];
    for &(tags, color, detail) in cases {
        let text = doctor(tags, false);
        let line = text
            .lines()
            .find(|l| l.trim_start().starts_with("update "))
            .unwrap();
        println!("{line}");
        assert!(
            line.contains(color) && line.contains("`autoUpdate` is off"),
            "{line}"
        );
        assert!(
            line.contains("v2-alpha.120") && line.contains(detail),
            "{line}"
        );
        let report: Value = serde_json::from_str(&doctor(tags, true)).unwrap();
        let update = report["data"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["area"] == "update")
            .unwrap();
        assert_eq!(update["ok"], true, "{update}");
        assert_eq!(update["unread"], color == "unproven", "{update}");
        assert!(line.ends_with(update["says"].as_str().unwrap()), "{line}");
    }
    // Turning updates off leaves the last job's wait on disk.
    let stale = json!({"candidate":"v2-alpha.121", "seen_ms":1, "looked_ms":86_400_001});
    write(home, ".ouro-cli/auto-update.json", &stale.to_string());
    let report: Value = serde_json::from_str(&doctor(&["v2-alpha.120"], true)).unwrap();
    let update = &report["data"]["auto_update"];
    assert_eq!(update["ok"], true, "{update}");
    assert!(
        update["says"]
            .as_str()
            .unwrap()
            .contains("v2-alpha.120 is current")
    );
}

pub(super) fn status_process(root: &Path, json: bool) -> (i32, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    cmd.args(["status", "--bundle"])
        .arg(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env_remove("OURO_AGENT_HOME");
    if json {
        cmd.arg("--json");
    }
    status_process_samples(|| {
        let start = Instant::now();
        let out = cmd.output().unwrap();
        let elapsed = start.elapsed();
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        (elapsed, (out.status.code().unwrap(), text))
    })
}

fn status_process_samples(mut launch: impl FnMut() -> (Duration, (i32, String))) -> (i32, String) {
    let (mut fastest, reply) = launch();
    // #5119, 2026-12-29: at most three launches filter a measured 4.47 s
    // scheduling outlier; a repeatable SQLite busy timeout (5 s) must still fail.
    for _ in 1..3 {
        if fastest.as_secs() < 4 {
            break;
        }
        fastest = fastest.min(launch().0);
    }
    assert!(fastest.as_secs() < 4, "{fastest:?}: {}", reply.1);
    reply
}

#[test]
fn status_launch_jitter_does_not_hide_the_first_reply_or_a_sqlite_wait() {
    let mut calls = 0;
    let reply = status_process_samples(|| {
        calls += 1;
        if calls == 1 {
            (
                Duration::from_millis(4470),
                (EXIT_REFUSED, "original response".into()),
            )
        } else {
            let elapsed = if calls == 2 {
                Duration::from_millis(4470)
            } else {
                Duration::from_secs(3)
            };
            (elapsed, (EXIT_DONE, "later response".into()))
        }
    });
    assert_eq!(calls, 3);
    assert_eq!(reply, (EXIT_REFUSED, "original response".into()));
    assert!(
        std::panic::catch_unwind(|| {
            status_process_samples(|| (Duration::from_secs(5), (EXIT_DONE, "locked".into())))
        })
        .is_err()
    );
}

#[test]
fn status_does_not_mistake_a_foreign_lock_for_a_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    std::fs::create_dir(root.join("state")).unwrap();
    let foreign = std::fs::File::create(root.join("state/daemon.starting")).unwrap();
    foreign.lock().unwrap();
    let (_, text) = status_process(&root, true);
    let data = &serde_json::from_str::<Value>(&text).unwrap()["data"];
    assert_ne!(data["status"], "starting");
    assert_eq!(data["daemon_running"], false);
    let up = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["up", "--foreground", "--synthetic", "--bundle"])
        .arg(&root)
        .args(["--addr", "invalid"])
        .env("HOME", dir.path())
        .env("USERPROFILE", dir.path())
        .output()
        .unwrap();
    assert!(!up.status.success());
    assert!(String::from_utf8_lossy(&up.stderr).contains("startup lock"));
    let left = std::fs::read_to_string(root.join("state/daemon.start-failed.json")).unwrap();
    assert!(left.contains("startup lock"), "{left}");
    assert!(!ouro_arc::bundle_db_path(&root).exists());
}

#[cfg(unix)]
#[test]
fn status_is_starting_while_preparing_the_desk() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let root = bundle(home, "stand-in");
    // The stand-in for Desk's git fetch asks status before preparation can finish.
    symlink(env!("CARGO_BIN_EXE_ouro-v2"), home.join("ouro-v2")).unwrap();
    symlink("/bin/ps", home.join("ps")).unwrap();
    write(home, "node", "");
    write(
        home,
        "git",
        "#!/bin/sh\nouro-v2 status --bundle \"$HOME/synthetic.ouro\" --json > \"$HOME/reply\"\nexit 1\n",
    );
    std::fs::set_permissions(home.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let up = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["up", "--foreground", "--bundle"])
        .arg(&root)
        .arg("--credential-file")
        .arg(home.join("missing"))
        .env("HOME", home)
        .env("PATH", home)
        .output()
        .unwrap();
    assert!(!up.status.success());
    let reply: Value = serde_json::from_slice(&std::fs::read(home.join("reply")).unwrap()).unwrap();
    assert_eq!(reply["data"]["status"], "starting");
    assert_eq!(reply["data"]["can_answer"], Value::Null);
    assert!(!root.join("state/daemon.starting.owner").exists());
    assert!(!ouro_arc::bundle_db_path(&root).exists());
}

#[test]
#[ignore = "subprocess fixture holding the real startup lock until its parent closes stdin"]
fn status_startup_lock_fixture() {
    use std::io::BufRead;

    let mut input = std::io::stdin().lock();
    let mut root = String::new();
    input.read_line(&mut root).unwrap();
    let _starting = ouro_daemon::control_api::Startup::begin(Path::new(root.trim_end())).unwrap();
    input.read_line(&mut String::new()).unwrap();
}

#[test]
fn status_during_startup_uses_the_live_startup_lock_not_a_leftover_file() {
    use std::io::Write;

    struct Startup(std::process::Child);
    impl Drop for Startup {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    std::fs::create_dir(root.join("state")).unwrap();
    let writer = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
    writer
        .execute_batch("BEGIN EXCLUSIVE; CREATE TABLE boot(x);")
        .unwrap();
    // An unrelated listener now owns the dead daemon's old port.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    write(
        &root,
        "state/daemon.json",
        &json!({"pid": 0, "addr": listener.local_addr().unwrap().to_string(),
                "token": "test", "agent": "synthetic", "started_at_ms": 1})
        .to_string(),
    );
    // Hold the real startup guard without a separate SQLite-open budget expiring underneath it.
    let mut startup = Startup(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::status_startup_lock_fixture",
                "--ignored",
                "--nocapture",
            ])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    writeln!(startup.0.stdin.as_mut().unwrap(), "{}", root.display()).unwrap();
    let start = std::time::Instant::now();
    while !root.join("state/daemon.starting.owner").exists() {
        assert!(startup.0.try_wait().unwrap().is_none());
        // #5119: healthy process startup gets ten seconds, not the status lock-wait guard.
        assert!(start.elapsed().as_secs() < 10);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let owner = std::fs::read(root.join("state/daemon.starting.owner")).unwrap();
    // #5119: exceed the accepted 4.47 s + 4.47 s + 3 s sampling case without expiring startup.
    std::thread::sleep(Duration::from_secs(12));
    assert!(startup.0.try_wait().unwrap().is_none());
    assert_eq!(
        std::fs::read(root.join("state/daemon.starting.owner")).unwrap(),
        owner
    );
    let (exit, text) = status_process(&root, false);
    assert_eq!(exit, EXIT_DONE, "{text}");
    assert!(text.contains("daemon is starting"), "{text}");
    let (exit, text) = status_process(&root, true);
    assert_eq!(exit, EXIT_DONE, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["data"]["status"], "starting");
    assert_eq!(v["data"]["ready"], false);
    assert_ne!(v["data"]["daemon_running"], true);
    assert!(v["data"].get("running_jobs").is_none());
    assert!(
        v["next"][0]["command"]
            .as_str()
            .unwrap()
            .starts_with("ouro-v2 status --bundle ")
    );
    drop(startup);
    // The dead process left a well-formed stamp. Another lock holder is still not it.
    let foreign = std::fs::File::create(root.join("state/daemon.starting")).unwrap();
    foreign.lock().unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    for json in [false, true] {
        let (exit, text) = status_process(&root, json);
        assert_eq!(exit, EXIT_REFUSED, "{text}");
        assert!(
            text.contains("locked") && text.contains("ouro-v2 status --bundle "),
            "{text}"
        );
        assert!(
            !text.contains("starting") && !text.contains("migrate-arc"),
            "{text}"
        );
        if json {
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["error"]["code"], "arc_store_error");
        }
    }
}

/// #4098: an agent from before the daemon kept its own files private has them open already.
#[cfg(unix)]
#[test]
fn a_daemon_under_an_ordinary_umask_closes_the_conversations_it_finds_open() {
    use std::os::unix::fs::PermissionsExt;
    struct Daemon(std::process::Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let db = ouro_arc::bundle_db_path(&root);
    drop(ouro_arc::ArcStore::open(&db).unwrap());
    write(&root, "state/sessions/old.history.json", "[]");
    let set = |rel: &str, mode| {
        std::fs::set_permissions(root.join(rel), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set("state", 0o755);
    set("state/ouro.db", 0o644);
    set("state/sessions", 0o755);

    let daemon = Command::new("/bin/sh")
        .args(["-c", r#"umask 022 && exec "$0" "$@""#])
        .arg(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["up", "--foreground", "--synthetic", "--bundle"])
        .arg(&root)
        .env("HOME", dir.path())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let mut daemon = Daemon(daemon);
    let start = std::time::Instant::now();
    while !root.join("state/daemon.json").exists() {
        assert!(daemon.0.try_wait().unwrap().is_none());
        assert!(start.elapsed().as_secs() < 30);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mode = |rel: &str| root.join(rel).metadata().unwrap().permissions().mode() & 0o777;
    for folder in ["state", "state/sessions"] {
        assert_eq!(mode(folder), 0o700, "{folder}");
    }
    for file in ["state/ouro.db", "state/ouro.db-wal", "state/ouro.db-shm"] {
        assert_eq!(mode(file), 0o600, "{file}");
    }
}

#[test]
fn status_reads_committed_work_beside_a_writer_without_upgrading_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    store.put_record("cares", "first", &json!({})).unwrap();
    store.set_flag("paused:cli", true, 1).unwrap();
    let db = ouro_arc::bundle_db_path(&root);
    let writer = rusqlite::Connection::open(&db).unwrap();
    writer
        .execute_batch("BEGIN IMMEDIATE; DELETE FROM cares;")
        .unwrap();
    let (exit, text) = status_process(&root, true);
    assert_eq!(exit, EXIT_DONE, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["data"]["state"]["records"]["cares"], 1);
    assert_eq!(v["data"]["senses"]["senses"][0]["paused"], true);
    assert!(db.with_extension("db-wal").metadata().unwrap().len() > 0);
    assert_eq!(v["data"]["daemon_running"], false);
    assert_eq!(v["data"]["can_answer"], false);
    assert_eq!(v["data"]["cannot_answer"], json!({"reason": "not_running"}));
    assert!(!root.join("state/daemon.starting").exists());
    drop(store);
    writer
        .execute_batch("ROLLBACK; PRAGMA journal_mode=DELETE; PRAGMA user_version=6;")
        .unwrap();
    let before = std::fs::read(&db).unwrap();
    let (exit, text) = status_process(&root, true);
    assert_eq!(exit, EXIT_REFUSED, "{text}");
    assert!(
        text.contains("schema") && text.contains("migrate-arc"),
        "{text}"
    );
    assert_eq!(std::fs::read(&db).unwrap(), before);
    assert!(!db.with_extension("db-wal").exists());
    writer.execute_batch("PRAGMA user_version=999;").unwrap();
    let (exit, text) = status_process(&root, false);
    assert_eq!(exit, EXIT_REFUSED, "{text}");
    assert!(
        text.contains("newer") && !text.contains("migrate-arc"),
        "{text}"
    );
    drop(writer);
    std::fs::write(&db, b"not a database").unwrap();
    let (exit, text) = status_process(&root, true);
    assert_eq!(exit, EXIT_REFUSED, "{text}");
    assert!(
        text.contains("not a database") && !text.contains("migrate-arc"),
        "{text}"
    );
}

fn slow_status_store(root: &Path) -> rusqlite::Connection {
    let store = ouro_arc::ArcStore::open_bundle(root).unwrap();
    for id in ["synthetic-outward-one", "synthetic-outward-two"] {
        store
            .put_record(ouro_arc::KIND_OBLIGATIONS, id, &json!({}))
            .unwrap();
    }
    store
        .put_record(
            ouro_arc::KIND_OBLIGATIONS_INNER,
            "synthetic-inner",
            &json!({}),
        )
        .unwrap();
    store.put_record("cares", "synthetic", &json!({})).unwrap();
    let writer = rusqlite::Connection::open(ouro_arc::bundle_db_path(root)).unwrap();
    writer.busy_timeout(std::time::Duration::ZERO).unwrap();
    writer
        .execute_batch(
            "PRAGMA wal_autocheckpoint=0;
         ALTER TABLE cares RENAME TO synthetic_cares;
         CREATE VIEW cares AS
         WITH RECURSIVE slow(n) AS (
           SELECT 1 FROM synthetic_cares
           UNION ALL SELECT n+1 FROM slow WHERE n<100000000
         ) SELECT n AS id FROM slow;",
        )
        .unwrap();
    drop(store);
    writer
}

fn checkpoint(writer: &rusqlite::Connection) -> i64 {
    writer
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn status_slow_read_names_the_missing_result_and_releases_its_wal_snapshot() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let writer = slow_status_store(&root);
    let cancel = Arc::new(AtomicBool::new(false));
    let stopped = std::thread::spawn({
        let root = root.clone();
        let cancel = cancel.clone();
        move || {
            let _budget = ouro_arc::ReadBudget::enter(Duration::from_secs(3), move || {
                cancel.load(Ordering::SeqCst)
            });
            call(&["status", "--bundle", root.to_str().unwrap(), "--json"])
        }
    });
    let start = Instant::now();
    loop {
        writer
            .execute("UPDATE synthetic_cares SET generation=generation+1", [])
            .unwrap();
        if checkpoint(&writer) == 1 {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "control: status never pinned WAL"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    cancel.store(true, Ordering::SeqCst);
    let out = stopped.join().unwrap();
    let result = json_of(&out);
    assert_eq!(out.exit, EXIT_REFUSED);
    assert_eq!(result["state"], "uncertain");
    assert_eq!(result["data"]["status"], "partial", "{result}");
    assert_eq!(result["data"]["daemon_running"], false, "{result}");
    assert!(
        result["summary"].as_str().unwrap().contains("partly read"),
        "{result}"
    );
    assert!(
        result["data"]["state"]["read_error"]
            .as_str()
            .unwrap()
            .contains("caller exited"),
        "{result}"
    );
    assert!(
        result["data"]["state"]["unread"]
            .as_array()
            .unwrap()
            .contains(&json!("records"))
    );
    assert!(result["data"]["running_jobs"].is_null(), "{result}");
    assert_eq!(
        checkpoint(&writer),
        0,
        "cancelled status released every read transaction"
    );
    eprintln!("synthetic status: pinned checkpoint=1; cancellation named; final checkpoint=0");
}

#[test]
fn a_real_database_error_in_the_work_counts_does_not_fail_status() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    drop(ouro_arc::ArcStore::open_bundle(&root).unwrap());
    rusqlite::Connection::open(ouro_arc::bundle_db_path(&root))
        .unwrap()
        .execute_batch("DROP TABLE turn_attempts; CREATE TABLE turn_attempts(x);")
        .unwrap();
    let out = call(&["status", "--bundle", root.to_str().unwrap(), "--json"]);
    let data = &json_of(&out)["data"];
    assert_eq!(out.exit, EXIT_DONE, "{data}");
    assert_eq!(data["ready"], true, "{data}");
    for part in ["self_healing", "recent_turn_failures"] {
        let why = data[part]["error"].as_str().unwrap();
        assert!(why.contains("no such column"), "{part}: {data}");
    }
}

#[test]
fn a_genuine_last_inbound_error_is_named_without_discarding_measured_status() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    store
        .put_record(ouro_arc::KIND_CARES, "synthetic", &json!({}))
        .unwrap();
    drop(store);
    rusqlite::Connection::open(ouro_arc::bundle_db_path(&root))
        .unwrap()
        .execute_batch(
            "ALTER TABLE inbound_journal RENAME COLUMN received_at_ms TO synthetic_unread_time",
        )
        .unwrap();
    let out = call(&["status", "--bundle", root.to_str().unwrap(), "--json"]);
    let answer = json_of(&out);
    let data = &answer["data"];
    assert_eq!(out.exit, EXIT_DONE, "{answer}");
    assert_eq!(data["ready"], true, "{answer}");
    assert_eq!(
        data["state"]["records"][ouro_arc::KIND_CARES],
        1,
        "{answer}"
    );
    assert!(data.get("last_inbound_ms").is_none(), "{answer}");
    assert!(
        data["last_inbound_error"]
            .as_str()
            .unwrap()
            .contains("received_at_ms"),
        "{answer}"
    );
    let text = call(&["status", "--bundle", root.to_str().unwrap()]);
    assert_eq!(text.exit, EXIT_DONE, "{}", text.stdout);
    assert!(
        text.stdout.contains("last inbound time unreadable"),
        "{}",
        text.stdout
    );
    assert!(text.stdout.contains("received_at_ms"), "{}", text.stdout);
}

#[test]
fn status_that_ran_out_of_time_keeps_what_memory_knows_and_names_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    drop(ouro_arc::ArcStore::open_bundle(&root).unwrap());
    let daemon = ouro_daemon::Daemon::open(&root).unwrap();
    let full = daemon.status().unwrap();
    let partial = {
        let _budget = ouro_arc::ReadBudget::enter(std::time::Duration::ZERO, || false);
        daemon.status().unwrap()
    };
    assert_eq!(partial["status"], "partial", "{partial}");
    assert_eq!(partial["ready"], false);
    let unread = partial["state"]["unread"].as_array().unwrap();
    for (key, value) in full.as_object().unwrap() {
        let named = unread.contains(&json!(key));
        assert!(
            named || partial.get(key).is_some(),
            "{key} is lost: {partial}"
        );
        assert!(
            named || !partial[key].is_null() || value.is_null(),
            "{key} is null and not named: {partial}"
        );
    }
    for key in ["pending_approvals", "running_jobs", "paused"] {
        assert!(
            partial[key].is_null() && unread.contains(&json!(key)),
            "{partial}"
        );
    }
    // Null here would say that nobody ever wrote, and let an update restart the agent.
    assert!(partial.get("last_inbound_ms").is_none(), "{partial}");
    assert_eq!(partial["active_turns"], full["active_turns"]);
    let sense = &partial["senses"]["senses"][0];
    assert_eq!(sense["name"], "cli", "{partial}");
    assert!(sense["paused"].is_null(), "{partial}");
    assert_eq!(partial["can_answer"], full["can_answer"]);
}

#[test]
fn a_running_agent_gives_a_partial_status_instead_of_reading_on() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let _writer = slow_status_store(&root);
    let daemon = ouro_daemon::Daemon::open(&root).unwrap();
    let status = daemon.status().unwrap();
    assert_eq!(status["status"], "partial", "{status}");
    let answer = daemon
        .execute_action(
            "get_status",
            &json!({}),
            None,
            &ouro_daemon::SyntheticModel,
            ouro_mind::LaneName::Outward,
        )
        .unwrap();
    assert_eq!(answer["ok"], false, "{answer}");
    assert_eq!(answer["outcome"]["state"], "uncertain", "{answer}");
    assert_eq!(answer["outcome"]["postcondition"]["holds"], false);
    assert_eq!(
        answer["data"], answer["structuredContent"]["ouro"]["data"],
        "{answer}"
    );
    assert_eq!(
        answer["structuredContent"]["ouro"]["tree"]["component"], "Card",
        "{answer}"
    );
}

#[test]
fn mcp_status_replies_with_unknowns_and_releases_wal_while_still_serving() {
    use std::io::{BufRead, BufReader, Write};

    struct Mcp {
        child: std::process::Child,
        reader: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for Mcp {
        fn drop(&mut self) {
            let state = self.child.try_wait();
            let stop = if matches!(state, Ok(Some(_))) {
                Ok(())
            } else {
                self.child.kill()
            };
            let exit = self.child.wait();
            let reader = self.reader.take().map(|r| r.join());
            if state.is_err() || stop.is_err() || exit.is_err() || matches!(reader, Some(Err(_))) {
                let why = format!(
                    "synthetic MCP cleanup: state={state:?}, stop={stop:?}, exit={exit:?}, reader={reader:?}"
                );
                if std::thread::panicking() {
                    eprintln!("{why}");
                } else {
                    panic!("{why}");
                }
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let writer = slow_status_store(&root);
    let mut mcp = Mcp {
        child: Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args([
                "mcp-serve",
                "--bundle",
                root.to_str().unwrap(),
                "--synthetic",
            ])
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .env("OURO_AGENT_HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .env("XDG_CACHE_HOME", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
        reader: None,
    };
    let mut stdin = mcp.child.stdin.take().unwrap();
    let stdout = mcp.child.stdout.take().unwrap();
    let (sent, replies) = std::sync::mpsc::channel();
    mcp.reader = Some(std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if sent.send(line).is_err() {
                break;
            }
        }
    }));
    let receive = |id: u64| {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let line = replies
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("synthetic MCP reply before the existing test deadline")
                .unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                break reply;
            }
        }
    };
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "synthetic-status", "version": "1"}}})
    )
    .unwrap();
    receive(1);
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .unwrap();
    let start = Instant::now();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "ouro_status", "arguments": {}}})
    )
    .unwrap();
    loop {
        writer
            .execute("UPDATE synthetic_cares SET generation=generation+1", [])
            .unwrap();
        if checkpoint(&writer) == 1 {
            break;
        }
        assert!(mcp.child.try_wait().unwrap().is_none());
        assert!(start.elapsed() < PATIENCE, "control: MCP never pinned WAL");
        std::thread::sleep(Duration::from_millis(10));
    }
    let reply = receive(2);
    let status = &reply["result"]["structuredContent"];
    assert_eq!(status["status"], "partial", "{reply}");
    assert_eq!(status["ready"], false, "{reply}");
    assert!(
        status["state"]["records"][ouro_arc::KIND_CARES].is_null(),
        "{reply}"
    );
    let measured: u64 = writer
        .query_row("SELECT COUNT(*) FROM obligations", [], |r| r.get(0))
        .unwrap();
    assert!(measured >= 2);
    assert_eq!(
        status["state"]["records"][ouro_arc::KIND_OBLIGATIONS],
        json!(measured),
        "{reply}"
    );
    assert!(
        status["state"]["unread"]
            .as_array()
            .unwrap()
            .contains(&json!("records.cares")),
        "{reply}"
    );
    assert!(
        status["state"]["unread"]
            .as_array()
            .unwrap()
            .contains(&json!("records")),
        "{reply}"
    );
    assert!(
        status["state"]["read_error"]
            .as_str()
            .unwrap()
            .contains("deadline expired"),
        "{reply}"
    );
    let text: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let mut reported = status.clone();
    let view = reported.as_object_mut().unwrap().remove("ouro").unwrap();
    assert_eq!(text, reported);
    assert_eq!(view["data"], reported);
    assert!(mcp.child.try_wait().unwrap().is_none());
    assert_eq!(
        checkpoint(&writer),
        0,
        "reply released the WAL while MCP stayed alive"
    );
    eprintln!(
        "synthetic MCP status: elapsed={:?}; pinned checkpoint=1; partial/unread reply; live-process checkpoint=0",
        start.elapsed()
    );
    drop(stdin);
    assert!(mcp.child.wait().unwrap().success());
}

#[test]
fn status_query_deadline_is_visible_in_text_and_json() {
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let writer = slow_status_store(&root);
    // A daemon that was killed: its run is still recorded and nothing holds its lock.
    std::fs::write(root.join("state/daemon-running.lock"), "").unwrap();
    std::fs::write(
        root.join("state/daemon-run.json"),
        json!({"active": {"id": 1, "pid": 1, "started_at_ms": 1_700_000_000_000_u64}}).to_string(),
    )
    .unwrap();
    for json in [false, true] {
        let started = Instant::now();
        let out = {
            let _budget = ouro_arc::ReadBudget::enter(Duration::from_millis(50), || false);
            let mut args = vec!["status", "--bundle", root.to_str().unwrap()];
            if json {
                args.push("--json");
            }
            call(&args)
        };
        assert!(started.elapsed() < Duration::from_secs(2));
        let text = if out.stdout.is_empty() {
            &out.stderr
        } else {
            &out.stdout
        };
        assert!(text.contains("deadline expired"), "{text}");
        assert!(
            text.contains("The daemon stopped without a clean exit"),
            "{text}"
        );
        assert_eq!(out.exit, EXIT_REFUSED);
        assert!(
            !text.contains("0 approval(s) waiting; 0 job(s) running"),
            "{text}"
        );
        assert!(!text.contains("senses: none configured"), "{text}");
        assert!(json || text.contains("pause unknown"), "{text}");
        assert!(json || text.contains("not read: "), "{text}");
        if json {
            let data = &json_of(&out)["data"];
            assert_eq!(data["self_healing"]["state_db"], "unreadable");
            assert!(
                data["self_healing"]["error"]
                    .as_str()
                    .unwrap()
                    .contains("deadline expired")
            );
            assert!(data["self_healing"]["failed_turns"].is_null());
        }
        assert_eq!(checkpoint(&writer), 0);
        eprintln!(
            "synthetic status deadline: json={json}, elapsed={:?}, checkpoint=0\n{}",
            started.elapsed(),
            text
        );
    }
}

#[cfg(unix)]
#[test]
fn status_exits_when_its_real_caller_exits_and_releases_the_wal() {
    use std::io::BufRead;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let writer = slow_status_store(&root);
    let result_file = dir.path().join("synthetic-status.json");
    let mut caller = Command::new("sh")
        .args([
            "-c",
            "\"$1\" status --bundle \"$2\" --json > \"$3\" & echo $!; wait",
            "synthetic-caller",
        ])
        .arg(env!("CARGO_BIN_EXE_ouro-v2"))
        .arg(&root)
        .arg(&result_file)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(caller.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pid: u32 = line.trim().parse().unwrap();
    let start = Instant::now();
    loop {
        writer
            .execute("UPDATE synthetic_cares SET generation=generation+1", [])
            .unwrap();
        if checkpoint(&writer) == 1 {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "status never held a snapshot"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    caller.kill().unwrap();
    caller.wait().unwrap();
    while ouro_sandbox::is_alive(pid) {
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "orphan status reader {pid}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let result = std::fs::read_to_string(result_file).unwrap();
    assert!(result.contains("caller exited"), "{result}");
    assert_eq!(checkpoint(&writer), 0);
    eprintln!(
        "synthetic real caller exit: status exited in {:?}; checkpoint=0; {result}",
        start.elapsed()
    );
}

#[test]
fn status_counts_jobs_on_v7_without_adding_a_machine_column() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    drop(ouro_arc::ArcStore::open_bundle(&root).unwrap());
    let db = ouro_arc::bundle_db_path(&root);
    let old = rusqlite::Connection::open(&db).unwrap();
    old.execute_batch(
        "PRAGMA journal_mode=DELETE;
         ALTER TABLE jobs DROP COLUMN machine_id;
         INSERT INTO jobs(job_id,pid,start_time_ns,command,sandbox_profile,status,log_path,generation)
         VALUES('example',1,1,'work','example','running','log',1);",
    ).unwrap();
    let before = std::fs::read(&db).unwrap();
    let (exit, text) = status_process(&root, true);
    assert_eq!(exit, EXIT_DONE, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["data"]["running_jobs"], 1);
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

#[test]
fn late_pause_cannot_undo_a_resume() {
    late_sense_action("pause", "resume");
}

#[test]
fn late_resume_cannot_undo_a_pause() {
    late_sense_action("resume", "pause");
}

fn late_sense_action(first: &str, last: &str) {
    use ouro_daemon::{Daemon, SyntheticModel};
    use ouro_mind::LaneName;
    use tiny_http::{Response, Server};

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let daemon = Daemon::open(&root).unwrap();
    daemon.set_paused(first == "pause").unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let desc = json!({"pid": std::process::id(), "addr": server.server_addr().to_string(),
        "token": "t", "agent": "synthetic", "started_at_ms": 1});
    write(&root, "state/daemon.json", &desc.to_string());
    let ask = |action: &str| {
        call(&[
            "senses",
            "--bundle",
            root.to_str().unwrap(),
            &format!("--{action}"),
            "--json",
        ])
    };

    // Answer the health check, take the request, then lose the reply and go silent.
    let input: Value = std::thread::scope(|scope| {
        scope.spawn(|| ask(first));
        let next = || server.recv_timeout(PATIENCE).unwrap().unwrap();
        let health = next();
        assert_eq!(health.url(), "/v1/health");
        health
            .respond(Response::from_string(r#"{"ok":true}"#))
            .unwrap();
        let mut request = next();
        assert_eq!(request.url(), format!("/v1/actions/{first}"));
        let input = serde_json::from_reader(request.as_reader()).unwrap();
        request.respond(Response::empty(503)).unwrap();
        input
    });
    let newer = json_of(&ask(last));
    let paused = last == "pause";
    assert_eq!(newer["data"]["paused"], paused, "{newer}");
    assert_eq!(daemon.is_paused(), paused);

    let late = daemon.execute_action(first, &input, None, &SyntheticModel, LaneName::Outward);
    assert_eq!(daemon.is_paused(), paused, "{late:?}");
    assert!(late.is_err(), "{late:?}");
}

#[test]
fn status_of_live_daemon_does_not_wait_for_another_writer() {
    use ouro_daemon::heart::copies::{Copies, Here, Place};
    use ouro_daemon::{ControlConfig, ControlServer, Daemon, SyntheticModel};
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let daemon = Arc::new(Daemon::open(&root).unwrap().with_machine("synthetic"));
    let store = daemon.arc_store().unwrap();
    // Exercise the synced bundle's waiting_for_home reads without starting sync or calling git.
    daemon.set_copies(Arc::new(Copies::new(
        Place {
            bundle: root.clone(),
            remote: "unused".into(),
            machine: "synthetic".into(),
            name: "synthetic".into(),
            host: String::new(),
            vault: None,
        },
        store.clone(),
        daemon.clock(),
        Box::new(Here::default),
        daemon.telemetry_sink(),
    )));
    let _server = ControlServer::start(
        Arc::clone(&daemon),
        Arc::new(SyntheticModel),
        None,
        ControlConfig::default(),
    )
    .unwrap();
    store.set_flag("paused", true, 1).unwrap();
    store.put_record("episodes", "first", &json!({})).unwrap();
    let writer = rusqlite::Connection::open(ouro_arc::bundle_db_path(&root)).unwrap();
    writer
        .execute_batch("BEGIN IMMEDIATE; DELETE FROM episodes;")
        .unwrap();
    let (exit, text) = status_process(&root, true);
    assert_eq!(exit, EXIT_DONE, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["data"]["daemon_running"], true);
    assert_eq!(v["data"]["waiting_for_home"], json!([]));
    assert_eq!(v["data"]["paused"], true);
    assert_eq!(v["data"]["state"]["records"]["episodes"], 1);
}

#[test]
fn doctor_exits_with_findings_when_the_bundle_has_a_blocking_problem() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("broken.ouro");
    write(&root, "agent.json", &json!({"name": "broken"}).to_string());
    let b = root.to_str().unwrap();
    let out = call(&["doctor", "--bundle", b, "--json"]);
    assert_eq!(out.exit, EXIT_FINDINGS);
    let v = json_of(&out);
    assert_eq!(v["data"]["ok"], false);
    assert!(!v["data"]["diagnostics"].as_array().unwrap().is_empty());

    let turn = call(&[
        "run-turn",
        "--bundle",
        b,
        "--synthetic",
        "--message",
        "hi",
        "--json",
    ]);
    assert_eq!(turn.exit, EXIT_REFUSED);
    assert_eq!(json_of(&turn)["error"]["code"], "bundle_not_ready");
}

#[test]
fn doctor_checks_live_imessage_health_for_healthy_rejected_webhooks_and_send_failures() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn spawn_health_server(
        status: u16,
        reason: &'static str,
        body: Value,
    ) -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body_str = body.to_string();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
                    body_str.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (port, handle)
    }

    fn imessage_bundle(dir: &Path, name: &str, port: u16) -> PathBuf {
        let root = dir.join(format!("{name}.ouro"));
        write(
            &root,
            "agent.json",
            &json!({
                "name": name,
                "outward": {"provider": "synthetic", "model": "m1"},
                "inner": {"provider": "synthetic", "model": "m1"},
                "senses": {
                    "cli": {"enabled": true},
                    "imessage": {
                        "enabled": true,
                        "health_url": format!("http://127.0.0.1:{port}/health")
                    }
                }
            })
            .to_string(),
        );
        write(&root, "psyche/SOUL.md", "I keep promises.");
        root
    }

    let dir = tempfile::tempdir().unwrap();

    // 1. Healthy /health -> imessage_sense_health ok. No daemon runs in these tests, so the
    // sense's own line is red for that (one warning) and nothing else is.
    let (healthy_port, h1) = spawn_health_server(
        200,
        "OK",
        json!({
            "ok": true,
            "consecutive_send_failures": 0,
            "last_success_ms": 1000,
            "last_inbound_ms": 2000,
            "rejected_webhooks": 0
        }),
    );
    let healthy_root = imessage_bundle(dir.path(), "healthy-im", healthy_port);
    let out1 = call(&[
        "doctor",
        "--bundle",
        healthy_root.to_str().unwrap(),
        "--json",
    ]);
    h1.join().unwrap();
    assert_eq!(out1.exit, EXIT_FINDINGS);
    let v1 = json_of(&out1);
    assert_eq!(v1["data"]["ok"], false);
    assert_eq!(v1["data"]["summary"]["warning"], 1);
    assert_eq!(v1["data"]["senses"][0]["code"], "daemon_not_running");
    assert!(
        v1["data"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["check"] == "imessage_sense_health" && c["ok"] == true)
    );

    // 2. rejected_webhooks > 0 -> exit 3 (findings), Warning diagnostic with redacted rejection + fix.
    let (rej_port, h2) = spawn_health_server(
        200,
        "OK",
        json!({
            "ok": true,
            "consecutive_send_failures": 0,
            "last_success_ms": 1000,
            "last_inbound_ms": null,
            "rejected_webhooks": 2,
            "last_webhook_rejection": {
                "status": 401,
                "path": "/bluebubbles-webhook?ouroWebhook=leak-me-not",
                "reason": "invalid webhook secret (?ouroWebhook=leak-me-not)",
                "at_ms": 99000
            }
        }),
    );
    let rej_root = imessage_bundle(dir.path(), "rej-im", rej_port);
    let out2 = call(&["doctor", "--bundle", rej_root.to_str().unwrap(), "--json"]);
    h2.join().unwrap();
    assert_eq!(out2.exit, EXIT_FINDINGS);
    let v2 = json_of(&out2);
    assert_eq!(v2["data"]["ok"], false);
    assert_eq!(v2["data"]["summary"]["warning"], 2);
    let diag2 = v2["data"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "imessage_webhook_rejected")
        .expect("imessage_webhook_rejected warning");
    assert_eq!(diag2["severity"], "warning");
    assert!(diag2["message"].as_str().unwrap().contains("HTTP 401"));
    assert!(
        diag2["message"]
            .as_str()
            .unwrap()
            .contains("/bluebubbles-webhook")
    );
    assert!(!out2.stdout.contains("leak-me-not"));
    assert!(
        diag2["repair"]
            .as_str()
            .unwrap()
            .contains("check BlueBubbles webhook URL/secret")
    );

    // 3. HTTP 503 with consecutive_send_failures > 0 -> exit 3 (findings), Warning diagnostic.
    let (fail_port, h3) = spawn_health_server(
        503,
        "Service Unavailable",
        json!({
            "ok": false,
            "consecutive_send_failures": 3,
            "last_error": "BlueBubbles HTTP 500 ?password=secret-pw-123: AppleEvent -1743",
            "last_failure_ms": 120000,
            "last_success_ms": 1000,
            "last_inbound_ms": 2000,
            "rejected_webhooks": 0
        }),
    );
    let fail_root = imessage_bundle(dir.path(), "fail-im", fail_port);
    let out3 = call(&["doctor", "--bundle", fail_root.to_str().unwrap(), "--json"]);
    h3.join().unwrap();
    assert_eq!(out3.exit, EXIT_FINDINGS);
    let v3 = json_of(&out3);
    assert_eq!(v3["data"]["ok"], false);
    assert_eq!(v3["data"]["summary"]["warning"], 2);
    let diag3 = v3["data"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "imessage_send_failing")
        .expect("imessage_send_failing warning");
    assert_eq!(diag3["severity"], "warning");
    assert!(
        diag3["message"]
            .as_str()
            .unwrap()
            .contains("3 consecutive outbound send failure(s)")
    );
    assert!(
        diag3["message"]
            .as_str()
            .unwrap()
            .contains("AppleEvent -1743")
    );
    assert!(!out3.stdout.contains("secret-pw-123"));

    // An answering sense can still report Apple's retries. Check the actual
    // human-readable warning, separately from the absent daemon in this fixture.
    let (port, server) = spawn_health_server(
        200,
        "OK",
        json!({"ok":true,"consecutive_send_failures":0,"rejected_webhooks":0,"apple_push":"retrying"}),
    );
    let root = imessage_bundle(dir.path(), "retrying-im", port);
    let out = call(&["doctor", "--bundle", root.to_str().unwrap()]);
    server.join().unwrap();
    assert_eq!(out.exit, EXIT_FINDINGS);
    let warning = out
        .stdout
        .lines()
        .find(|l| l.contains("Apple push connection"))
        .unwrap();
    assert!(
        warning.contains("red") && warning.contains("Texts may be waiting"),
        "{warning}"
    );
    assert!(
        warning.contains("cannot reconnect") && warning.contains("doctor"),
        "{warning}"
    );
    writeln!(std::io::stdout().lock(), "Synthetic doctor: {warning}").unwrap();
}

#[test]
fn run_turn_synthetic_keeps_a_session_and_replays_are_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "anthropic");
    let b = root.to_str().unwrap();
    let args = [
        "run-turn",
        "--bundle",
        b,
        "--synthetic",
        "--session",
        "a",
        "--message",
        "hello",
        "--inbound-key",
        "k1",
        "--json",
    ];

    let first = json_of(&call(&args));
    assert_eq!(first["data"]["status"], "completed");
    assert_eq!(first["data"]["text"], "synthetic reply: hello");
    assert!(
        first["next"][0]["command"]
            .as_str()
            .unwrap()
            .contains("run-turn")
    );

    let replay = json_of(&call(&args));
    assert_eq!(replay["data"]["status"], "duplicate");
}

#[test]
fn a_real_provider_without_a_credential_is_refused_and_never_called() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "anthropic");
    let out = call(&[
        "run-turn",
        "--bundle",
        root.to_str().unwrap(),
        "--message",
        "hi",
        "--json",
    ]);
    assert_eq!(out.exit, EXIT_REFUSED);
    let v = json_of(&out);
    assert_eq!(v["error"]["code"], "credential_required");
    assert_eq!(v["error"]["repair"]["actor"], "agent-runnable");

    let unknown = bundle(&dir.path().join("x"), "mystery");
    let out = call_with(
        &[
            "run-turn",
            "--bundle",
            unknown.to_str().unwrap(),
            "--message",
            "hi",
            "--credential-stdin",
            "--json",
        ],
        "test-credential\n",
    );
    assert_eq!(json_of(&out)["error"]["code"], "provider_unsupported");
}

#[test]
fn the_ouro_v2_binary_boots_a_synthetic_bundle_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let b = root.to_str().unwrap();
    let exe = env!("CARGO_BIN_EXE_ouro-v2");
    let run_bin = |args: &[&str]| {
        Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };

    assert!(
        run_bin(&["migrate-arc", "--bundle", b, "--json"])
            .status
            .success()
    );

    let turn = run_bin(&[
        "run-turn",
        "--bundle",
        b,
        "--message",
        "end to end",
        "--json",
    ]);
    assert!(
        turn.status.success(),
        "{}",
        String::from_utf8_lossy(&turn.stderr)
    );
    let v: Value = serde_json::from_slice(&turn.stdout).unwrap();
    assert_eq!(v["data"]["text"], "synthetic reply: end to end");
    // No daemon runs, so the reply alone must not pass for one's.
    assert_eq!(v["data"]["mode"], "local", "{v}");
    let said = String::from_utf8_lossy(&turn.stderr);
    assert!(said.contains("daemon isn't running"), "{said}");
    let up = format!("ouro-v2 up --bundle {}", ouro_core::ouro_cli::shell_word(b));
    assert!(said.contains(&up), "{said}");

    // Whoever asks for a local turn isn't told of it.
    let asked = run_bin(&["run-turn", "--bundle", b, "--local", "--message", "hi"]);
    assert!(asked.status.success());
    let said = String::from_utf8_lossy(&asked.stderr);
    assert!(!said.contains("isn't running"), "{said}");

    let tool = run_bin(&[
        "run-turn",
        "--bundle",
        b,
        "--session",
        "t",
        "--message",
        r#"/tool schedule_task {"title":"Tram","prompt":"Look at the tram times.","in_minutes":60}"#,
        "--json",
    ]);
    let v: Value = serde_json::from_slice(&tool.stdout).unwrap();
    assert_eq!(v["data"]["status"], "completed", "{v}");
    let s: Value =
        serde_json::from_slice(&run_bin(&["status", "--bundle", b, "--json"]).stdout).unwrap();
    assert_eq!(s["data"]["state"]["records"]["scheduled_tasks"], 1, "{v}");
}

fn serve(command: &str, bundle: &str, requests: &[Value]) -> Vec<Value> {
    use std::io::{BufRead, BufReader, Write};
    let mut child = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args([command, "--bundle", bundle, "--synthetic"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for r in requests {
        writeln!(stdin, "{r}").unwrap();
    }
    // Tool calls may complete on worker threads: wait for every answer before closing stdin.
    let mut pending = requests.iter().filter(|r| r.get("id").is_some()).count();
    let mut replies = Vec::new();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    while pending > 0 {
        let v: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        if v.get("id").is_some() && v.get("method").is_none() {
            pending -= 1;
        }
        replies.push(v);
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
    replies
}

#[test]
fn mcp_serve_speaks_mcp_over_stdio_and_drives_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let b = root.to_str().unwrap();
    assert_eq!(
        call(&["migrate-arc", "--bundle", b, "--json"]).exit,
        EXIT_DONE
    );
    let replies = serve(
        "mcp-serve",
        b,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "ouro_delegate", "arguments": {"task": "hello over mcp"}}}),
        ],
    );
    let by_id = |id: u64| replies.iter().find(|r| r["id"] == json!(id)).unwrap();
    assert_eq!(by_id(1)["result"]["protocolVersion"], "2025-11-25");
    let tools = by_id(2)["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "send_message"));
    assert_ne!(by_id(3)["result"]["isError"], json!(true), "{}", by_id(3));
    assert!(by_id(3)["result"].to_string().contains("completed"));
}

#[test]
fn acp_serve_runs_a_prompt_and_streams_the_reply() {
    use std::io::{BufRead, BufReader, Write};
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let b = root.to_str().unwrap();
    assert_eq!(
        call(&["migrate-arc", "--bundle", b, "--json"]).exit,
        EXIT_DONE
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["acp-serve", "--bundle", b, "--synthetic"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut send = |v: Value| writeln!(stdin, "{v}").unwrap();
    let mut until = |id: u64, seen: &mut Vec<Value>| loop {
        let v: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        let done = v["id"] == json!(id);
        seen.push(v.clone());
        if done {
            return v;
        }
    };
    let mut seen = Vec::new();
    send(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
    );
    assert_eq!(
        until(1, &mut seen)["result"]["agentInfo"]["name"],
        "ouroboros"
    );
    send(json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {"cwd": dir.path().to_str().unwrap(), "mcpServers": []}}));
    let session = until(2, &mut seen)["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    send(
        json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {
        "sessionId": session, "prompt": [{"type": "text", "text": "hello over acp"}]}}),
    );
    let done = until(3, &mut seen);
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    assert!(
        seen.iter().any(|v| v["method"] == "session/update"),
        "the reply streams as session/update: {seen:?}"
    );
    drop(send);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn serve_commands_are_listed_and_need_the_process_stdio() {
    let help = json_of(&call(&["help", "--json"]));
    let names: Vec<&str> = help["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"mcp-serve") && names.contains(&"acp-serve"));
    let mcp = help["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "mcp-serve")
        .unwrap();
    assert!(
        mcp["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "--agent")
    );
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let refused = call(&[
        "mcp-serve",
        "--bundle",
        root.to_str().unwrap(),
        "--synthetic",
        "--json",
    ]);
    assert_eq!(refused.exit, EXIT_REFUSED);
}

fn named_bundle(dir: &Path, name: &str, provider: &str) -> PathBuf {
    let root = dir.join(format!("{name}.ouro"));
    write(
        &root,
        "agent.json",
        &json!({
            "name": name,
            "outward": {"provider": provider, "model": "m1"},
            "inner": {"provider": provider, "model": "m1"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    );
    write(&root, "psyche/SOUL.md", "I keep promises.");
    root
}

#[test]
fn resolve_agent_bundle_supports_agent_home_standard_bundles_and_default() {
    let tmp = tempfile::tempdir().unwrap();
    let agent_home = tmp.path().join("agent-home");
    let user_home = tmp.path().join("user-home");

    let alpha = named_bundle(&agent_home, "alpha", "synthetic");
    let lib = tmp.path().join("agent-home/SerpentGuide.ouro");
    write(
        &lib,
        "agent.json",
        &json!({"name": "SerpentGuide", "kind": "library"}).to_string(),
    );
    let beta = named_bundle(&user_home.join("AgentBundles"), "beta", "synthetic");

    // OURO_AGENT_HOME finds named bundle directly
    assert_eq!(
        resolve_agent_bundle("alpha", Some(&agent_home), Some(&user_home)).unwrap(),
        alpha
    );
    // Trailing .ouro suffix is accepted
    assert_eq!(
        resolve_agent_bundle("alpha.ouro", Some(&agent_home), Some(&user_home)).unwrap(),
        alpha
    );
    // "default" resolves to the single non-library bundle (ignoring library bundles)
    assert_eq!(
        resolve_agent_bundle("default", Some(&agent_home), Some(&user_home)).unwrap(),
        alpha
    );
    // OURO_AGENT_HOME pointing directly at a bundle directory works
    assert_eq!(
        resolve_agent_bundle("alpha", Some(&alpha), None).unwrap(),
        alpha
    );
    assert_eq!(
        resolve_agent_bundle("default", Some(&alpha), None).unwrap(),
        alpha
    );
    // Without OURO_AGENT_HOME, resolves against <home>/AgentBundles/<name>.ouro
    assert_eq!(
        resolve_agent_bundle("beta", None, Some(&user_home)).unwrap(),
        beta
    );
    assert_eq!(
        resolve_agent_bundle("default", None, Some(&user_home)).unwrap(),
        beta
    );

    // Multiple non-library bundles without default.ouro refuses ambiguously and lists them
    let _gamma = named_bundle(&agent_home, "gamma", "synthetic");
    match resolve_agent_bundle("default", Some(&agent_home), None) {
        Err(AgentResolveError::NotFound {
            name, available, ..
        }) => {
            assert_eq!(name, "default");
            assert_eq!(available, vec!["alpha", "gamma"]);
        }
        other => panic!("expected NotFound, got {other:?}"),
    }

    // Rejects path traversal and empty names
    for bad in ["", "   ", "../escape", "a/b", "a\\b", "C:foo"] {
        assert!(
            matches!(
                resolve_agent_bundle(bad, Some(&agent_home), None),
                Err(AgentResolveError::InvalidName { .. })
            ),
            "{bad}"
        );
    }
}

fn serve_with_env(args: &[&str], envs: &[(&str, &str)], requests: &[Value]) -> Vec<Value> {
    use std::io::{BufRead, BufReader, Write};
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    cmd.args(args)
        .env_remove("OURO_AGENT_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for r in requests {
        writeln!(stdin, "{r}").unwrap();
    }
    let mut pending = requests.iter().filter(|r| r.get("id").is_some()).count();
    let mut replies = Vec::new();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    while pending > 0 {
        let line = lines
            .next()
            .unwrap_or_else(|| panic!("mcp-serve closed stdout early"))
            .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id").is_some() && v.get("method").is_none() {
            pending -= 1;
        }
        replies.push(v);
    }
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "mcp-serve exited with {status}");
    replies
}

#[test]
fn mcp_serve_resolves_agent_flag_respects_bundle_precedence_and_errors_with_ax() {
    let tmp = tempfile::tempdir().unwrap();
    let agent_home = tmp.path().join("ouro-home");
    let user_home = tmp.path().join("fake-home");

    let named = named_bundle(&agent_home, "aria", "synthetic");
    assert_eq!(
        call(&["migrate-arc", "--bundle", named.to_str().unwrap(), "--json"]).exit,
        EXIT_DONE
    );
    let default_home = named_bundle(&user_home.join("AgentBundles"), "default", "synthetic");
    assert_eq!(
        call(&[
            "migrate-arc",
            "--bundle",
            default_home.to_str().unwrap(),
            "--json"
        ])
        .exit,
        EXIT_DONE
    );

    let init_reqs = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    ];

    // 1. --agent resolves via OURO_AGENT_HOME
    let replies = serve_with_env(
        &["mcp-serve", "--agent", "aria", "--synthetic"],
        &[("OURO_AGENT_HOME", agent_home.to_str().unwrap())],
        &init_reqs,
    );
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");

    // 2. --agent default resolves via ~/AgentBundles/default.ouro (matching plugins/ouroboros-agent/mcp.json)
    let home_key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let replies = serve_with_env(
        &["mcp-serve", "--agent", "default", "--synthetic"],
        &[(home_key, user_home.to_str().unwrap())],
        &init_reqs,
    );
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");

    // 3. Explicit --bundle takes precedence over --agent (even if --agent does not exist)
    let replies = serve_with_env(
        &[
            "mcp-serve",
            "--bundle",
            named.to_str().unwrap(),
            "--agent",
            "does-not-exist",
            "--synthetic",
        ],
        &[("OURO_AGENT_HOME", agent_home.to_str().unwrap())],
        &init_reqs,
    );
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");

    // 4. Missing agent returns Ouro AX error (both JSON outcome/1 and single-line text Fix:)
    let missing_json = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["mcp-serve", "--agent", "ghost", "--synthetic", "--json"])
        .env("OURO_AGENT_HOME", &agent_home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(missing_json.status.code(), Some(EXIT_REFUSED));
    assert!(missing_json.stderr.is_empty());
    let v: Value = serde_json::from_slice(&missing_json.stdout).unwrap();
    assert_eq!(v["ax"], "outcome/1");
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "agent_not_found");
    assert_eq!(v["error"]["repair"]["actor"], "agent-runnable");
    assert_eq!(v["error"]["detail"]["available"], json!(["aria"]));
    assert!(v["error"]["fix"].as_str().unwrap().contains("--agent aria"));

    let missing_text = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["mcp-serve", "--agent", "ghost", "--synthetic"])
        .env("OURO_AGENT_HOME", &agent_home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(missing_text.status.code(), Some(EXIT_REFUSED));
    assert!(missing_text.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&missing_text.stderr);
    let trimmed = stderr.trim_end_matches('\n');
    assert!(
        !trimmed.contains('\n'),
        "expected one-line error: {trimmed}"
    );
    assert!(trimmed.starts_with("ouro-v2: --agent ghost:"), "{trimmed}");
    assert!(trimmed.contains("Fix:"), "{trimmed}");

    // 5. Traversal in --agent exits with usage error (exit 2)
    let bad = call(&["mcp-serve", "--agent", "../escape", "--json"]);
    assert_eq!(bad.exit, EXIT_USAGE);
    assert_eq!(json_of(&bad)["error"]["code"], "usage");
}

/// Another agent reaches this one by name, the way it would try `--to <name>` in Orca: `run-turn --agent <name>`.
#[test]
fn run_turn_reaches_an_agent_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let agent_home = tmp.path().join("ouro-home");
    named_bundle(&agent_home, "aria", "synthetic");
    let run_turn = |agent: &str, more: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args([
                "run-turn",
                "--agent",
                agent,
                "--synthetic",
                "--message",
                "hello from another agent",
                "--json",
            ])
            .args(more)
            .env("OURO_AGENT_HOME", &agent_home)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };

    let reached = run_turn("aria", &[]);
    assert_eq!(
        reached.status.code(),
        Some(EXIT_DONE),
        "{}",
        String::from_utf8_lossy(&reached.stderr)
    );
    let v: Value = serde_json::from_slice(&reached.stdout).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["target"]["id"], "cli");
    assert!(
        agent_home.join("aria.ouro/state/ouro.db").exists(),
        "the turn ran in aria's bundle"
    );

    // A caller keeps its own conversation by naming it.
    let own = run_turn("aria", &["--session", "orca-worker"]);
    assert_eq!(own.status.code(), Some(EXIT_DONE));
    let v: Value = serde_json::from_slice(&own.stdout).unwrap();
    assert_eq!(v["target"]["id"], "orca-worker");
    // Its suggested next turn goes to the same agent and conversation.
    assert_eq!(
        v["next"][0]["command"],
        format!(
            "ouro-v2 run-turn --bundle {} --session orca-worker --message <next> --json",
            ouro_core::ouro_cli::path_word(&agent_home.join("aria.ouro"))
        )
    );

    let missing = run_turn("ghost", &[]);
    assert_eq!(missing.status.code(), Some(EXIT_REFUSED));
    let v: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(v["error"]["code"], "agent_not_found");
    assert_eq!(v["error"]["detail"]["available"], json!(["aria"]));

    let help = json_of(&call(&["help", "--json"]));
    let declared = help["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "run-turn")
        .unwrap();
    assert!(
        declared["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "--agent")
    );
    assert!(
        declared["refusals"]
            .as_array()
            .unwrap()
            .contains(&json!("agent_not_found"))
    );
}

/// Every `ouro-v2 run-turn` command in the README must use only flags run-turn takes, including the one it gives Orca
/// agents and scripts for reaching an agent ("Reaching an agent from Orca or a script", which
/// src/__tests__/docs/reaching-agents.contract.test.ts pins).
#[test]
fn readme_run_turn_commands_use_only_flags_run_turn_takes() {
    let readme =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../README.md"))
            .expect("the repo README must be readable");
    // A command line starts with the binary, bare or as a path; prose that names the command has words before it.
    let commands: Vec<&str> = readme
        .lines()
        .filter_map(|line| line.split_once("ouro-v2 run-turn "))
        .filter(|(binary, _)| !binary.contains(' '))
        .map(|(_, flags)| flags)
        .collect();
    assert!(
        !commands.is_empty(),
        "the README gives no run-turn command to check"
    );
    let help = json_of(&call(&["help", "--json"]));
    let run_turn = help["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "run-turn")
        .unwrap();
    let declared: Vec<&str> = run_turn["flags"]
        .as_array()
        .unwrap()
        .iter()
        .chain(help["global_flags"].as_array().unwrap())
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    for flags in commands {
        let used: Vec<&str> = flags
            .split_whitespace()
            .filter(|word| word.starts_with("--"))
            .collect();
        assert!(used.contains(&"--message"), "{flags}");
        for flag in used {
            assert!(
                declared.contains(&flag),
                "the README's `ouro-v2 run-turn {flags}` uses {flag}, which run-turn doesn't take"
            );
        }
    }
}

/// v1's `ouro msg` reads this file to learn that ouro-v2 serves a bundle (src/heart/daemon/v2-daemon.ts), so a message
/// isn't queued where ouro-v2 never looks. Its place and its `pid` are that contract.
#[test]
fn daemon_descriptor_names_its_process_where_v1_looks() {
    let tmp = tempfile::tempdir().unwrap();
    let descriptor: ouro_daemon::DaemonDescriptor = serde_json::from_value(json!({
        "pid": 4242,
        "addr": "127.0.0.1:1",
        "token": "t",
        "agent": "aria",
        "started_at_ms": 1,
    }))
    .unwrap();
    let path = ouro_daemon::write_descriptor(tmp.path(), &descriptor).unwrap();
    assert_eq!(path, tmp.path().join("state").join("daemon.json"));
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written["pid"], 4242);
}

#[test]
fn version_flag_reports_version_in_text_and_json_without_bundle() {
    let text = call(&["--version"]);
    assert_eq!(text.exit, EXIT_DONE);
    let commit = match env!("OURO_BUILD_COMMIT") {
        "" => "unknown",
        sha => sha,
    };
    assert_eq!(
        text.stdout.trim(),
        format!("ouro-v2 {} ({commit})", cli_version())
    );
    assert!(text.stderr.is_empty());

    let short = call(&["-V"]);
    assert_eq!(short.exit, EXIT_DONE);
    assert_eq!(short.stdout, text.stdout);

    let js = call(&["--version", "--json"]);
    assert_eq!(js.exit, EXIT_DONE);
    let v = json_of(&js);
    assert_eq!(v["ax"], "outcome/1");
    assert_eq!(v["action"], "version");
    assert_eq!(v["data"]["tool"], "ouro-v2");
    assert_eq!(v["data"]["version"], cli_version());
    assert_eq!(v["data"]["commit"], commit);
    assert!(v["data"].get("on_main").is_some());
    // What `rollback` would go back to: nothing here.
    assert_eq!(v["data"]["previous"], Value::Null);
    assert_eq!(v["data"]["hold"], Value::Null);
    let back = call(&["rollback", "--json"]);
    assert_eq!(back.exit, 1);
    let error = &json_of(&back)["error"];
    assert_eq!(error["code"], "no_previous_build");
    assert!(error["fix"].as_str().unwrap().contains("update --version"));
}

fn assert_socket_after_up(up: &Value, status: &Value) {
    let data = &status["data"];
    let source = if data["daemon_addr"].is_string() {
        "daemon"
    } else if data["daemon_silent"].is_object() {
        "local fallback (daemon not answering)"
    } else {
        "local"
    };
    let expected = up["data"]["sense_socket"].as_str();
    let actual = data["sense_socket"].as_str();
    let same_socket = expected.is_some() && actual == expected;
    assert!(
        data["daemon_running"] == true && same_socket,
        "status after up: {}",
        json!({
            "source": source,
            "daemon_running": data["daemon_running"].as_bool(),
            "ready": data["ready"].as_bool(),
            "up_has_socket": expected.is_some(),
            "status_has_socket": actual.is_some(),
            "same_socket": same_socket,
            "daemon_silent": data["daemon_silent"]["why"].as_str(),
        })
    );
}

#[test]
fn status_keeps_the_socket_from_up_when_the_running_daemon_stops_answering() {
    for hang_up_on in ["/v1/health", "/v1/status"] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path(), "synthetic");
        let b = root.to_str().unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let socket = root.join("custom.sock");
        write(
            &root,
            "state/daemon.json",
            &json!({
                "pid": std::process::id(), "addr": server.server_addr().to_string(),
                "agent": "synthetic", "token": "test", "started_at_ms": 1,
                "sense_socket": socket,
            })
            .to_string(),
        );
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let next = |paths: &[&str]| {
                    let request = server
                        .recv_timeout(ouro_daemon::ControlClient::DEFAULT_READ_TIMEOUT)
                        .unwrap()
                        .expect("control request");
                    assert!(paths.contains(&request.url()), "{}", request.url());
                    request
                };
                let answer = |path| {
                    next(&[path])
                        .respond(tiny_http::Response::from_string(r#"{"ok":true}"#))
                        .unwrap();
                };
                answer("/v1/health");
                answer("/v1/usage");
                if hang_up_on == "/v1/status" {
                    answer("/v1/health");
                }
                // Drop the reply, not the listener: the daemon still runs. A machine that stalled past
                // the health check's two seconds skips the status request, owes the same answer, and
                // goes straight to noting the command's use.
                drop(next(&[hang_up_on, "/v1/usage"]).into_writer());
            });
            let up = json_of(&call(&["up", "--synthetic", "--bundle", b, "--json"]));
            assert_eq!(up["data"]["already_running"], true);
            assert!(up["data"]["sense_socket"] == json!(socket));
            let status = json_of(&call(&["status", "--bundle", b, "--json"]));
            assert_socket_after_up(&up, &status);
            let data = &status["data"];
            assert_eq!(data["status"], "not_answering");
            assert_eq!(data["ready"], false);
            assert_eq!(data["daemon_silent"]["pid"], std::process::id());
            assert!(data.get("daemon_addr").is_none());
        });
    }
}

#[test]
fn up_binds_sense_socket_and_mcp_serve_proxies_to_live_daemon() {
    let dir = tempfile::tempdir().unwrap();
    // Use a real provider in agent.json so standalone mcp-serve without --synthetic would fail
    // for missing credentials; succeeding proves mcp-serve proxied to the live daemon!
    let root = bundle(dir.path(), "anthropic");
    let b = root.to_str().unwrap();
    let exe = env!("CARGO_BIN_EXE_ouro-v2");

    assert_eq!(
        call(&["migrate-arc", "--bundle", b, "--json"]).exit,
        EXIT_DONE
    );

    let up_out = Command::new(exe)
        .args(["up", "--bundle", b, "--synthetic", "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        up_out.status.success(),
        "up failed: {}",
        String::from_utf8_lossy(&up_out.stderr)
    );
    let up_v: Value = serde_json::from_slice(&up_out.stdout).unwrap();
    assert_eq!(up_v["data"]["already_running"], false);
    #[cfg(any(unix, windows))]
    {
        let sock = up_v["data"]["sense_socket"]
            .as_str()
            .expect("sense_socket reported");
        assert!(std::fs::symlink_metadata(sock).is_ok(), "up socket missing");
    }

    let st_out = Command::new(exe)
        .args(["status", "--bundle", b, "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        st_out.status.success(),
        "status after up failed: {}",
        String::from_utf8_lossy(&st_out.stderr)
    );
    let st_v: Value = serde_json::from_slice(&st_out.stdout).unwrap();
    #[cfg(any(unix, windows))]
    assert_socket_after_up(&up_v, &st_v);
    #[cfg(not(any(unix, windows)))]
    assert_eq!(st_v["data"]["daemon_running"], true);

    // Launch mcp-serve WITHOUT --synthetic against the live daemon.
    let replies = serve_with_env(
        &["mcp-serve", "--bundle", b],
        &[],
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "ouro_status", "arguments": {}}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "ouro_obligations", "arguments": {}}}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
                "name": "send_message", "arguments": {"message": "hello live daemon"}}}),
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {
                "name": "ouro_delegate", "arguments": {"task": "live subtask"}}}),
        ],
    );
    let by_id = |id: u64| replies.iter().find(|r| r["id"] == json!(id)).unwrap();
    assert_eq!(by_id(2)["result"]["structuredContent"]["ready"], true);
    #[cfg(any(unix, windows))]
    assert!(by_id(2)["result"]["structuredContent"]["sense_socket"].is_string());
    assert_eq!(by_id(3)["result"]["structuredContent"]["total"], 1);
    assert_eq!(
        by_id(4)["result"]["structuredContent"]["status"],
        "completed"
    );
    assert_eq!(
        by_id(4)["result"]["structuredContent"]["text"],
        "synthetic reply: hello live daemon"
    );
    assert_eq!(
        by_id(5)["result"]["structuredContent"]["result"]["status"],
        "completed"
    );

    // The live daemon counted each MCP tool the client called.
    let usage_out = Command::new(exe)
        .args(["ax", "usage", "--bundle", b, "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let usage: Value = serde_json::from_slice(&usage_out.stdout).unwrap();
    for tool in [
        "ouro_status",
        "ouro_obligations",
        "send_message",
        "ouro_delegate",
    ] {
        let calls = usage["data"]["surfaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["kind"] == "mcp" && s["name"] == tool)
            .map(|s| s["calls"].clone());
        assert_eq!(calls, Some(json!(1)), "{tool}: {usage}");
    }

    let down_out = Command::new(exe)
        .args(["down", "--bundle", b, "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(down_out.status.success());
}

#[test]
fn background_up_forwards_credential_stdin_and_rejects_oversized_stdin() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let agent = format!("bg-cred-{}", std::process::id());
    let root = dir.path().join(format!("{agent}.ouro"));
    write(&root, ".gitignore", "state/\n");
    write(
        &root,
        "agent.json",
        &json!({
            "name": agent,
            "outward": {"provider": "github-copilot", "model": "gemini-4-neon"},
            "inner": {"provider": "synthetic", "model": "m1"},
            "senses": {"cli": {"enabled": true}},
            // Or it downloads the real one.
            "desk": false,
        })
        .to_string(),
    );
    write(
        &root,
        "psyche/SOUL.md",
        "Keep credentials off argv and env.",
    );
    let b = root.to_str().unwrap();
    let exe = env!("CARGO_BIN_EXE_ouro-v2");

    struct DownGuard {
        exe: &'static str,
        bundle: String,
    }
    impl Drop for DownGuard {
        fn drop(&mut self) {
            let _ = Command::new(self.exe)
                .args(["down", "--bundle", &self.bundle, "--json"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let _guard = DownGuard {
        exe,
        bundle: b.to_string(),
    };

    // A daemon with no stored Copilot credential still serves the other lane and the sense socket.
    let degraded = dir.path().join("d.ouro");
    let degraded_bundle = degraded.to_str().unwrap();
    for path in ["agent.json", "psyche/SOUL.md"] {
        write(
            &degraded,
            path,
            &std::fs::read_to_string(root.join(path)).unwrap(),
        );
    }
    let _degraded_guard = DownGuard {
        exe,
        bundle: degraded_bundle.to_string(),
    };
    let no_cred = Command::new(exe)
        .args(["up", "--bundle", degraded_bundle, "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(no_cred.status.success(), "{no_cred:?}");
    let no_cred_json: Value = serde_json::from_slice(&no_cred.stdout).unwrap();
    #[cfg(unix)]
    assert!(Path::new(no_cred_json["data"]["sense_socket"].as_str().unwrap()).exists());
    assert_eq!(no_cred_json["data"]["already_running"], false);
    let desc = ouro_daemon::read_descriptor(&degraded).unwrap();
    let client = ouro_daemon::ControlClient::from_descriptor(&desc);
    let send = |lane: &str| {
        client
            .post_turn(
                &format!("/v1/conversations/missing-credential-{lane}/messages"),
                &json!({"lane": lane, "message": "Is this lane up?"}),
            )
            .unwrap()
    };
    let (status, outward) = send("outward");
    assert_ne!(status, 200, "{outward}");
    assert!(
        outward.to_string().contains("needs a credential"),
        "{outward}"
    );
    let (status, inner) = send("inner");
    assert_eq!(status, 200, "{inner}");
    assert_eq!(inner["status"], "completed", "{inner}");
    assert!(client.health().is_ok());
    let doctor = call(&["doctor", "--bundle", degraded_bundle, "--json"]);
    assert_eq!(doctor.exit, EXIT_FINDINGS);
    let report = json_of(&doctor);
    let finding = report["data"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["code"] == "lane_credential_not_stored")
        .expect("doctor names the credential the running daemon lacks");
    assert_eq!(finding["actor"], "agent-runnable");
    assert!(finding["message"].as_str().unwrap().contains("`outward`"));
    let sign_in = finding["repair"].as_str().unwrap();
    assert_eq!(
        sign_in, "sign in: `ouro auth --agent d --provider github-copilot`",
        "by the folder, as `ouro --agent` takes it"
    );
    assert!(
        !report["data"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["code"]
                .as_str()
                .unwrap_or_default()
                .starts_with("custody_provider_")),
        "a plain doctor leaves recovery custody to --probe"
    );
    let probed = call(&["doctor", "--bundle", degraded_bundle, "--probe", "--json"]);
    assert_eq!(probed.exit, EXIT_FINDINGS);
    let probed = json_of(&probed);
    let about_it = probed["data"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| {
            let code = f["code"].as_str().unwrap_or_default();
            code.starts_with("lane_credential_") || code == "lane_model_unanswered"
        });
    assert_eq!(
        about_it.count(),
        1,
        "one missing credential is one finding: {probed}"
    );
    let custody = probed["data"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["code"] == "custody_provider_vault_not_configured")
        .expect(
            "doctor says the credential has no vault to be backed up in, not that no copy exists",
        );
    assert_eq!(custody["actor"], "human-choice");
    assert!(
        custody["message"]
            .as_str()
            .unwrap()
            .contains("`github-copilot`")
    );
    assert_eq!(call(&["down", "--bundle", degraded_bundle]).exit, EXIT_DONE);

    // 2. Oversized --credential-stdin (> 64 KiB) is refused cleanly before spawning.
    let oversized = call_with(
        &["up", "--bundle", b, "--credential-stdin", "--json"],
        &"x".repeat(64 * 1024 + 1),
    );
    assert_eq!(oversized.exit, EXIT_REFUSED);
    assert_eq!(json_of(&oversized)["error"]["code"], "credential_error");

    // 3. Background `up --credential-stdin` pipes the credential over child stdin so the detached
    //    `--foreground` daemon boots and passes `/v1/health`.
    let mut child = Command::new(exe)
        .args(["up", "--bundle", b, "--credential-stdin", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"gho_test_background_stdin_token\n")
        .unwrap();
    let up = child.wait_with_output().unwrap();
    assert!(
        up.status.success(),
        "background up --credential-stdin failed: stdout={} stderr={}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );
    let up_json: Value = serde_json::from_slice(&up.stdout).unwrap();
    assert_eq!(up_json["ok"], true);
    assert_eq!(up_json["data"]["already_running"], false);

    // 4. Confirm the background daemon is live and responds to status, then shut it down.
    let status = Command::new(exe)
        .args(["status", "--bundle", b, "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(status.status.success());
    let st_json: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(st_json["data"]["daemon_running"], true);

    let down = Command::new(exe)
        .args(["down", "--bundle", b, "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(down.status.success());
    let down_json: Value = serde_json::from_slice(&down.stdout).unwrap();
    assert_eq!(down_json["data"]["was_running"], true);
}

#[test]
fn up_says_why_a_daemon_ended_while_starting() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "anthropic");
    let b = root.to_str().unwrap();
    let taken = dir.path().join("somebody-elses-file");
    std::fs::write(&taken, "kept").unwrap();
    let asked = Instant::now();
    let up = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["up", "--bundle", b, "--synthetic", "--json"])
        .args(["--sense-socket", taken.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let took = asked.elapsed();
    assert!(!up.status.success());
    let v: Value = serde_json::from_slice(&up.stdout).unwrap();
    println!("took {took:?}: {}", v["error"]["problem"]);
    let problem = v["error"]["problem"].as_str().unwrap();
    assert!(
        problem.starts_with("the daemon stopped while starting: cannot bind sense socket")
            && problem.contains("refusing to replace"),
        "{v}"
    );
    assert!(
        v["error"]["fix"]
            .as_str()
            .unwrap()
            .contains("--sense-socket")
    );
    // Half the minute it used to wait, so a busy runner's slow process start doesn't fail this.
    assert!(took < Duration::from_secs(30), "took {took:?}");
    assert_eq!(std::fs::read_to_string(&taken).unwrap(), "kept");
}

/// `up` in the background, as a person runs it, and the problem and fix it gives.
fn failed_up(root: &Path, extra: &[&str]) -> (String, String) {
    let up = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["up", "--synthetic", "--json", "--bundle"])
        .arg(root)
        .args(extra)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!up.status.success());
    let v: Value = serde_json::from_slice(&up.stdout).unwrap();
    println!("{}\n  Fix: {}", v["error"]["problem"], v["error"]["fix"]);
    let said = |key: &str| v["error"][key].as_str().unwrap().to_string();
    (said("problem"), said("fix"))
}

#[test]
fn up_suggests_another_address_only_when_the_address_is_the_problem() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "anthropic");
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    for addr in [addr.as_str(), "0.0.0.0:0", "no-such-name"] {
        let (problem, fix) = failed_up(&root, &["--addr", addr]);
        assert!(problem.contains(addr), "{problem}");
        assert!(fix.contains("leave out `--addr`"), "{fix}");
    }
}

/// Runs the command `fix` gives that starts with `start`, and says whether it succeeded.
fn follow(fix: &str, start: &str) -> bool {
    let command = fix
        .split('`')
        .find(|said| said.starts_with(start))
        .unwrap_or_else(|| panic!("no `{start}` in: {fix}"));
    let args = command
        .split(' ')
        .skip(1)
        .map(|word| word.trim_matches(['\'', '"']));
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    println!(
        "{command}: {}\n{}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out.status.success()
}

/// Moves the database and every file named for it into a new folder, as the fix says to.
fn move_database(db: &Path, kept: &Path) {
    std::fs::create_dir(kept).unwrap();
    for entry in std::fs::read_dir(db.parent().unwrap()).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if name == "ouro.db" || name.starts_with("ouro.db-") {
            // Windows refuses while a daemon that was just told to stop still has the file. 10
            // seconds: a guess by butler-sanctuary on 2026-12-29 (#5025), far above what one takes.
            let until = Instant::now() + Duration::from_secs(10);
            while let Err(e) = std::fs::rename(entry.path(), kept.join(&name)) {
                if e.kind() == std::io::ErrorKind::NotFound {
                    break; // SQLite removes its `-wal` and `-shm` as it closes.
                }
                assert!(cfg!(windows) && Instant::now() < until, "{name}: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn start_and_stop(root: &Path) {
    for args in [
        &["up", "--synthetic", "--bundle"][..],
        &["down", "--bundle"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(args)
            .arg(root)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn made_up_rows(db: &Path) -> i64 {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row("SELECT count(*) FROM made_up", [], |row| row.get(0))
        .unwrap()
}

/// A database whose newest row is only in its `-wal`: the bytes of both files.
fn database_with_a_wal(db: &Path) -> (Vec<u8>, Vec<u8>) {
    let live = rusqlite::Connection::open(db).unwrap();
    live.execute_batch(
        "PRAGMA journal_mode=WAL; CREATE TABLE made_up(x); INSERT INTO made_up VALUES(1);
         PRAGMA wal_checkpoint(TRUNCATE); PRAGMA wal_autocheckpoint=0;
         INSERT INTO made_up VALUES(2);",
    )
    .unwrap();
    let read = |name: &str| std::fs::read(db.with_file_name(name)).unwrap();
    let files = (read("ouro.db"), read("ouro.db-wal"));
    assert!(!files.1.is_empty());
    files
}

#[test]
fn a_folder_where_the_database_goes_is_replaced_by_a_backup_and_nothing_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "anthropic");
    let b = root.to_str().unwrap();
    let db = ouro_arc::bundle_db_path(&root);
    drop(ouro_arc::ArcStore::open_bundle(&root).unwrap());
    let made = json_of(&call(&["backup", "--bundle", b, "--json"]));
    let backup = PathBuf::from(made["data"]["path"].as_str().unwrap());
    let (_, wal) = database_with_a_wal(&db);
    // The old database went somewhere else, and left its latest changes behind.
    move_database(&db, &dir.path().join("gone"));
    std::fs::create_dir(&db).unwrap();
    std::fs::write(db.join("inside"), "kept").unwrap();
    std::fs::write(db.with_file_name("ouro.db-wal"), &wal).unwrap();

    let (problem, fix) = failed_up(&root, &[]);
    assert!(
        problem.contains("unable to open database file"),
        "{problem}"
    );
    assert!(fix.contains("is a folder"), "{fix}");
    assert!(follow(&fix, "ouro-v2 down"));
    let kept = dir.path().join("kept");
    move_database(&db, &kept);
    assert!(follow(&fix, "ouro-v2 backup verify"));
    std::fs::copy(&backup, &db).unwrap();
    start_and_stop(&root);
    assert!(follow(&fix, "ouro-v2 backup --bundle"), "it is intact");
    assert_eq!(std::fs::read(kept.join("ouro.db/inside")).unwrap(), b"kept");
    assert_eq!(std::fs::read(kept.join("ouro.db-wal")).unwrap(), wal);
}

#[test]
fn an_unreadable_database_is_replaced_by_the_newest_good_copy() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "anthropic");
    let b = root.to_str().unwrap();
    let db = ouro_arc::bundle_db_path(&root);
    drop(ouro_arc::ArcStore::open_bundle(&root).unwrap());
    let (main, wal) = database_with_a_wal(&db);
    let made = json_of(&call(&["backup", "--bundle", b, "--json"]));
    let good = PathBuf::from(made["data"]["path"].as_str().unwrap());
    let bad = good.with_file_name("ouro-29990101T000000.000Z.db");
    std::fs::write(&bad, "").unwrap();
    move_database(&db, &dir.path().join("first"));
    std::fs::write(&db, "not a database").unwrap();

    let (problem, fix) = failed_up(&root, &[]);
    assert!(problem.contains("file is not a database"), "{problem}");
    assert_eq!(std::fs::read(&db).unwrap(), b"not a database");
    assert!(follow(&fix, "ouro-v2 down"));
    let kept = dir.path().join("kept");
    move_database(&db, &kept);
    assert_eq!(
        std::fs::read(kept.join("ouro.db")).unwrap(),
        b"not a database"
    );
    assert!(!follow(&fix, "ouro-v2 backup verify"), "the newest is bad");
    assert!(follow(&fix, "ouro-v2 backup list"));
    std::fs::copy(&good, &db).unwrap();
    start_and_stop(&root);
    assert_eq!(made_up_rows(&db), 2);

    // No backup, so the copy comes from elsewhere: a damaged one is caught, and a good one in
    // two files loses nothing.
    std::fs::rename(good.parent().unwrap(), dir.path().join("backups")).unwrap();
    move_database(&db, &dir.path().join("second"));
    std::fs::write(&db, "not a database").unwrap();
    let (_, fix) = failed_up(&root, &[]);
    assert!(fix.contains("There's no backup"), "{fix}");
    assert!(follow(&fix, "ouro-v2 down"));
    move_database(&db, &dir.path().join("third"));
    let mut damaged = main.clone();
    damaged[100..600].fill(0x5A);
    std::fs::write(&db, damaged).unwrap();
    assert!(!follow(&fix, "ouro-v2 backup --bundle"), "it is damaged");
    assert!(fix.contains("move that copy's files out again"), "{fix}");
    move_database(&db, &dir.path().join("fourth"));
    std::fs::write(&db, main).unwrap();
    std::fs::write(db.with_file_name("ouro.db-wal"), wal).unwrap();
    assert!(follow(&fix, "ouro-v2 backup --bundle"));
    start_and_stop(&root);
    assert_eq!(made_up_rows(&db), 2);
}

#[test]
fn up_keeps_a_newer_database_and_one_that_may_be_fine() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "anthropic");
    let db = ouro_arc::bundle_db_path(&root);
    drop(ouro_arc::ArcStore::open_bundle(&root).unwrap());
    let change = |sql: &str| {
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    };
    change("DROP TABLE turn_attempts;");
    let (_, fix) = failed_up(&root, &[]);
    assert!(fix.contains("it may be fine"), "{fix}");
    change("PRAGMA user_version=999;");
    let (_, fix) = failed_up(&root, &[]);
    assert!(fix.contains("ouro-v2 update"), "{fix}");
}

#[test]
fn a_daemon_that_cannot_open_its_bundle_leaves_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(root.join("agent.json"), "{").unwrap();
    let b = root.to_str().unwrap();
    let left = root.join("state/daemon.start-failed.json");
    json_of(&call(&["up", "--check", "--bundle", b, "--json"]));
    assert!(!left.exists(), "a check starts nothing");
    let v = json_of(&call(&["up", "--foreground", "--bundle", b, "--json"]));
    let kept: Value = serde_json::from_slice(&std::fs::read(&left).unwrap()).unwrap();
    assert_eq!(kept["error"]["problem"], v["error"]["problem"]);
}

#[test]
fn up_refuses_a_path_too_long_for_its_socket_before_it_starts_anything() {
    let dir = tempfile::tempdir().unwrap();
    let deep = dir.path().join("a".repeat(120));
    std::fs::create_dir(&deep).unwrap();
    let root = bundle(&deep, "synthetic");
    let b = root.to_str().unwrap();
    let len = root.join("state").join("sense.sock").as_os_str().len();
    let longest = if cfg!(target_os = "macos") { 103 } else { 107 };
    for args in [
        &["up", "--bundle", b, "--json"][..],
        &["up", "--check", "--bundle", b, "--json"],
    ] {
        let asked = Instant::now();
        let v = json_of(&call(args));
        println!("took {:?}: {}", asked.elapsed(), v["error"]["problem"]);
        let problem = v["error"]["problem"].as_str().unwrap();
        assert!(
            problem.ends_with(&format!(
                "its path is {len} bytes and this system allows {longest}, so it is {} too long",
                len - longest
            )),
            "{v}"
        );
    }
    assert!(!root.join("state/daemon.starting").exists());
}

#[test]
fn up_check_says_whether_the_daemon_would_start_and_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let check = |provider: &str, extra: &[&str]| {
        let root = bundle(dir.path(), provider);
        let root = root.to_str().unwrap();
        let mut args = vec!["up", "--foreground", "--check", "--bundle", root, "--json"];
        args.extend(extra);
        let out = call(&args);
        assert!(!Path::new(root).join("state/daemon.json").exists());
        (out.exit, json_of(&out))
    };
    for provider in ["synthetic", "github-copilot"] {
        let (exit, v) = check(provider, &[]);
        assert_eq!(exit, EXIT_DONE, "{v}");
        assert_eq!(v["summary"], "The daemon for `synthetic` would start.");
    }
    let missing_file = dir.path().join("not-a-credential");
    let (exit, v) = check(
        "github-copilot",
        &["--credential-file", missing_file.to_str().unwrap()],
    );
    assert_eq!(exit, EXIT_REFUSED);
    assert_eq!(v["error"]["code"], "credential_error");
}

#[test]
fn restart_stops_nothing_without_a_launch_agent_and_doctor_shows_the_last_one_that_failed() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let b = root.to_str().unwrap();
    let v = json_of(&call(&["restart", "--bundle", b, "--json"]));
    assert_eq!(v["error"]["code"], "restart_failed", "{v}");
    let problem = v["error"]["problem"].as_str().unwrap();
    assert!(
        problem.starts_with("nothing was stopped: it is not running"),
        "{v}"
    );

    std::fs::create_dir_all(root.join("state")).unwrap();
    let line = "2026-12-22T03:54:43Z Failed: it does not answer. Fix: read its log\n";
    std::fs::write(root.join("state/restart.log"), line).unwrap();
    let doctor = call(&["doctor", "--bundle", b]);
    assert_ne!(doctor.exit, EXIT_DONE);
    assert!(
        doctor
            .stdout
            .contains("The last restart failed at 2026-12-22T03:54:43Z: it does not answer"),
        "{}",
        doctor.stdout
    );
}

#[test]
fn models_says_why_it_cannot_list_and_which_lane_to_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let root = root.to_str().unwrap();
    let out = call(&["models", "--bundle", root, "--json"]);
    assert_eq!(out.exit, 1, "{out:?}");
    let v = json_of(&out);
    assert_eq!(v["error"]["code"], "models_unavailable", "{v}");

    let out = call(&["models", "--bundle", root, "--use", "m2", "--json"]);
    assert_eq!(out.exit, 1, "{out:?}");
    let v = json_of(&out);
    assert_eq!(v["error"]["code"], "lane_ambiguous", "{v}");
    assert!(v.to_string().contains("--lane outward"), "{v}");

    let out = call(&[
        "models", "--bundle", root, "--use", "m2", "--test", "--json",
    ]);
    assert_eq!(out.exit, 2, "{out:?}");
    let unchanged = std::fs::read_to_string(Path::new(root).join("agent.json")).unwrap();
    assert!(unchanged.contains("\"m1\""));

    for only in [&[][..], &["--provider", "synthetic"]] {
        let out = call(&[&["models", "--bundle", root, "--test", "--json"], only].concat());
        assert_eq!(out.exit, 0, "{out:?}");
        let v = json_of(&out);
        assert!(v.to_string().contains("Nothing to test"), "{v}");
        assert_eq!(v["data"]["unset"], json!([]), "{v}");
    }
    let out = call(&["models", "--bundle", root, "--test", "--provider", "opnai"]);
    assert_eq!(out.exit, 2, "{out:?}");
    assert!(out.stderr.contains("openai-codex"), "{out:?}");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod first_up {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::os::unix::fs::PermissionsExt;

    const NAME: &str = "ouro-9b68fdec-439f-4e3e-b443-f829b08f5753";

    // The service manager publishes a descriptor on start. Only the test process answers it.
    struct Machine {
        home: tempfile::TempDir,
        root: PathBuf,
        server: std::sync::Arc<tiny_http::Server>,
    }

    impl Machine {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let h = home.path();
            let root = h.join("AgentBundles/Ada.ouro");
            write(
                &root,
                "agent.json",
                r#"{"name":"Ada","desk":false,"outward":{"provider":"anthropic","model":"m"},"inner":{"provider":"anthropic","model":"m"}}"#,
            );
            write(&root, "bundle-meta.json", r#"{"engine":"rust-v2"}"#);
            write(&root, ".gitignore", "state/\ndesk/.state/\n");
            write(&root, "psyche/SOUL.md", "Remember me.");
            write(
                &root,
                "state/first-backup.json",
                &json!({"name":NAME,"attempt":"fixture","files":{
                    ".gitignore":STANDARD.encode("state/\ndesk/.state/\n"),
                    "agent.json":STANDARD.encode(std::fs::read(root.join("agent.json")).unwrap()),
                    "bundle-meta.json":STANDARD.encode(r#"{"engine":"rust-v2"}"#),
                    "psyche/SOUL.md":STANDARD.encode("Remember me.")
                }})
                .to_string(),
            );
            write(&root, "desk/.state/index", "machine only");
            write(&root, ".env", "local only");
            let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
            write(
                h,
                "descriptor",
                &json!({
                    "agent":"Ada","pid":std::process::id(),"token":"fixture","started_at_ms":1,
                    "addr":server.server_addr().to_string()
                })
                .to_string(),
            );
            let listener = server.clone();
            std::thread::spawn(move || {
                while let Ok(q) = listener.recv() {
                    q.respond(tiny_http::Response::from_string("{}")).unwrap();
                }
            });
            let script = |name: &str, body: &str| {
                let rel = format!("bin/{name}");
                write(h, &rel, &format!("#!/bin/sh\nset -eu\n{body}\n"));
                std::fs::set_permissions(h.join(rel), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            };
            script("id", "echo 501");
            script(
                "plutil",
                r#"case "$2" in
              json) /bin/cat "$5";;
              xml1) /bin/cp "$5" "$4";;
              *) exit 1;;
            esac"#,
            );
            script(
                "launchctl",
                r#"case "$1 $2" in
              print\ */bot.*) test -f "$HOME/${2##*/}.loaded";;
              print-disabled*) if [ -f "$HOME/disabled" ]; then echo '"bot.ouro.v2.Ada" => disabled'; fi;;
              bootstrap*) label=${3##*/}; label=${label%.plist}
                echo "$label" >> "$HOME/changes"; : > "$HOME/$label.loaded"
                if [ "$label" = bot.ouro.v2.Ada ]; then /bin/cp "$HOME/descriptor" "$B/state/daemon.json"; fi;;
              bootout*) exit 1;;
            esac"#,
            );
            script(
                "systemctl",
                r#"case "$2" in
              daemon-reload) echo reload >> "$HOME/changes";;
              is-enabled) test -f "$HOME/$3.enabled";;
              is-active) test ! -f "$HOME/no-manager"; test -f "$HOME/$3.active"
                test ! -f "$HOME/state" || /usr/bin/grep -qx active "$HOME/state";;
              show) test ! -f "$HOME/no-manager" || exit 1
                if [ "$3" = --property=LoadState ]; then echo not-found; exit; fi
                if [ "$3" = --property=ActiveState ]; then
                  if [ -f "$HOME/state" ]; then /bin/cat "$HOME/state"
                  elif [ -f "$HOME/$5.active" ]; then echo active; else echo inactive; fi; exit; fi
                unit="$HOME/.config/systemd/user/$5"; test -f "$unit"; echo "$unit";;
              enable) name=${4:-$3}; echo "$name" >> "$HOME/changes"; : > "$HOME/$name.enabled"
                if [ "$3" = --now ]; then : > "$HOME/$name.active"; fi;;
              start) : > "$HOME/$3.active"; echo start >> "$HOME/changes"
                if [ -f "$HOME/reason" ]; then
                  at=$(/bin/date +%s)999; why=$(/bin/cat "$HOME/reason")
                  echo "{\"pid\":1,\"at_ms\":$at,\"error\":$why}" > "$B/state/daemon.start-failed.json"
                elif [ "$3" = ouro-v2-daemon-Ada.service ]; then /bin/cp "$HOME/descriptor" "$B/state/daemon.json"; fi;;
              stop) echo "$3" > "$HOME/stopped";;
              *) exit 1;;
            esac"#,
            );
            script(
                "loginctl",
                r#"case "$*" in
              show-user*) if [ -f "$HOME/linger" ]; then echo yes; else echo no; fi;;
              *enable-linger*) if [ -f "$HOME/reason" ]; then /bin/sleep 1.1; fi; : > "$HOME/linger";;
              *) exit 1;;
            esac"#,
            );
            script(
                "gh",
                r#"case "$*" in
              "api --hostname github.com user") test ! -f "$HOME/offline"
                if [ -f "$HOME/switched" ]; then echo '{"login":"bob","id":43}'; else echo '{"login":"alice","id":42}'; fi;;
              "api --hostname github.com user/repos -f name=$NAME -F private=true -f description=Ouro backup fixture")
                test ! -d "$HOME/copy.git"; /usr/bin/git init -q --bare "$HOME/copy.git"
                echo create >> "$HOME/changes"; /bin/cat "$HOME/repo";;
              "api --hostname github.com repos/alice/$NAME") test -d "$HOME/copy.git"; /bin/cat "$HOME/repo";;
              *) exit 1;;
            esac"#,
            );
            script(
                "git",
                r#"case "$*" in
              *" push "*) echo push >> "$HOME/changes"; test ! -f "$HOME/interrupt";;
            esac
            /usr/bin/git -c "url.file://$HOME/copy.git.insteadOf=https://github.com/alice/$NAME.git" "$@"
            case "$*" in *" push "*) test ! -f "$HOME/lost-reply";; esac"#,
            );
            let machine = Self { home, root, server };
            machine.visibility("private");
            machine
        }

        fn visibility(&self, visibility: &str) {
            write(
                self.home.path(),
                "repo",
                &json!({
                    "id":77,"owner":{"id":42},"full_name":format!("alice/{NAME}"),"description":"Ouro backup fixture",
                    "visibility":visibility,"private":visibility!="public"
                })
                .to_string(),
            );
        }

        fn cli(&self, verb: &str) -> Value {
            let out = self.run(verb);
            assert!(out.status.success(), "{out:?}");
            serde_json::from_slice(&out.stdout).unwrap()
        }

        fn run(&self, verb: &str) -> std::process::Output {
            let h = self.home.path();
            Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
                .env_clear()
                .env("HOME", h)
                .env("PATH", h.join("bin"))
                .env("B", &self.root)
                .env("NAME", NAME)
                .env("GIT_ALLOW_PROTOCOL", "file")
                .current_dir(h)
                .arg(verb)
                .arg("--json")
                .stdin(Stdio::null())
                .output()
                .unwrap()
        }

        fn changes(&self) -> String {
            std::fs::read_to_string(self.home.path().join("changes")).unwrap()
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            self.server.unblock();
        }
    }

    #[test]
    fn up_makes_it_start_with_the_machine() {
        let m = Machine::new();
        let h = m.home.path();
        write(h, "offline", "");
        let up = m.cli("up");
        assert_eq!(up["data"]["already_running"], false, "{up}");
        assert!(up.to_string().contains("gh auth login"), "{up}");
        // `hatch` passes this on.
        let startup = if cfg!(target_os = "macos") {
            "Installed a LaunchAgent for the next login."
        } else {
            "systemd starts ouro-v2-daemon-Ada.service when Linux starts."
        };
        assert_eq!(up["data"]["startup"], startup, "{up}");
        assert!(!h.join("copy.git").exists());
        if cfg!(target_os = "macos") {
            let file = h.join("Library/LaunchAgents/bot.ouro.v2.Ada.plist");
            let job: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
            assert_eq!(
                job["ProgramArguments"],
                json!([
                    std::fs::canonicalize(env!("CARGO_BIN_EXE_ouro-v2")).unwrap(),
                    "up",
                    "--foreground",
                    "--bundle",
                    m.root
                ])
            );
            assert_eq!(job["RunAtLoad"], true);
            assert_eq!(job["KeepAlive"], true);
            assert!(h.join("bot.ouro.v2.Ada.minder.loaded").exists());
        } else {
            let unit = h.join(".config/systemd/user/ouro-v2-daemon-Ada.service");
            let text = std::fs::read_to_string(unit).unwrap();
            assert!(
                text.contains(" up --foreground --bundle ") && text.contains("Restart=on-failure")
            );
            assert!(
                h.join("linger").exists() && h.join("ouro-v2-daemon-Ada.service.enabled").exists()
            );
            assert!(h.join("ouro-v2-minder-Ada.timer.active").exists());
            std::fs::rename(m.root.join("state/daemon.json"), h.join("old")).unwrap();
            m.cli("down");
            assert_eq!(
                std::fs::read_to_string(h.join("stopped")).unwrap().trim(),
                "ouro-v2-daemon-Ada.service"
            );
        }
    }

    #[test]
    fn up_twice_changes_nothing() {
        let m = Machine::new();
        let h = m.home.path();
        m.cli("up");
        let first = m.changes();
        let again = m.cli("up");
        assert_eq!(again["data"]["already_running"], true);
        assert_eq!(again["data"]["first_backup"]["previously_verified"], true);
        assert_eq!(m.changes(), first);
        let loaded = h.join(if cfg!(target_os = "macos") {
            "bot.ouro.v2.Ada.minder.loaded"
        } else {
            "ouro-v2-minder-Ada.timer.active"
        });
        std::fs::rename(&loaded, h.join("interrupted")).unwrap();
        m.cli("up");
        assert!(loaded.exists(), "finished loading the minder");
        assert_eq!(m.changes().lines().filter(|l| *l == "push").count(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_reason_left_while_systemd_is_still_being_set_up_is_heard() {
        let m = Machine::new();
        let reason = json!({"code":"made_up","exit":1,"thing":"up","problem":"made up"});
        write(m.home.path(), "reason", &reason.to_string());
        let out = m.run("up");
        assert!(!out.status.success());
        let up: Value = serde_json::from_slice(&out.stdout).unwrap();
        let problem = up["error"]["problem"].as_str().unwrap();
        assert!(
            problem.starts_with("the daemon stopped while starting: made up"),
            "{up}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn down_with_a_file_but_no_service_still_works() {
        let m = Machine::new();
        let h = m.home.path();
        write(h, "offline", "");
        write(
            h,
            ".config/systemd/user/ouro-v2-minder-Ada.service",
            "another service",
        );
        let up = m.cli("up");
        assert!(up.to_string().contains("not a minder job"), "{up}");
        write(h, "no-manager", "");
        std::fs::rename(m.root.join("state/daemon.json"), h.join("old")).unwrap();
        assert!(m.cli("down")["data"]["systemd_unit"].is_null());
        assert!(!h.join("stopped").exists());
    }

    /// #5059: after a failure systemd waits before it starts the service again, and `down` left that
    /// wait alone.
    #[cfg(target_os = "linux")]
    #[test]
    fn down_ends_a_service_that_systemd_is_about_to_start_again() {
        let m = Machine::new();
        let h = m.home.path();
        write(h, "offline", "");
        m.cli("up");
        std::fs::rename(m.root.join("state/daemon.json"), h.join("old")).unwrap();
        for (state, ended) in [
            ("activating", true),
            ("deactivating", true),
            ("failed", false),
            ("inactive", false),
        ] {
            write(h, "state", state);
            write(h, "stopped", "");
            let down = m.cli("down");
            let unit = &down["data"]["systemd_unit"];
            assert_eq!(
                unit == "ouro-v2-daemon-Ada.service",
                ended,
                "{state}: {down}"
            );
            let stopped = std::fs::read_to_string(h.join("stopped")).unwrap();
            assert_eq!(stopped.trim(), "ouro-v2-daemon-Ada.service", "{state}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn down_knows_its_service_by_another_path_to_the_same_bundle() {
        let m = Machine::new();
        let h = m.home.path();
        write(h, "offline", "");
        m.cli("up");
        std::fs::rename(m.root.join("state/daemon.json"), h.join("old")).unwrap();
        std::os::unix::fs::symlink(&m.root, h.join("100% $mine")).unwrap();
        let escaped = h.join("100%% $$mine");
        let unit = h.join(".config/systemd/user/ouro-v2-daemon-Ada.service");
        let text = std::fs::read_to_string(&unit).unwrap();
        let (_, end) = text.split_once("\" --lane").unwrap();
        let start = "[Service]\nExecStart=\"/opt/older/ouro-v2\" up --foreground --bundle";
        std::fs::write(
            &unit,
            format!("{start} \"{}\" --lane{end}", escaped.display()),
        )
        .unwrap();
        let down = m.cli("down");
        assert_eq!(down["data"]["systemd_unit"], "ouro-v2-daemon-Ada.service");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_disabled_daemon_job_does_not_promise_startup() {
        let m = Machine::new();
        let h = m.home.path();
        write(h, "offline", "");
        write(h, "disabled", "");
        std::fs::copy(h.join("descriptor"), m.root.join("state/daemon.json")).unwrap();
        let up = m.cli("up");
        assert!(up.to_string().contains("launchctl enable"), "{up}");
        assert!(!up.to_string().contains("for the next login"));
    }

    #[test]
    fn a_hatchling_name_with_spaces_gets_both_jobs() {
        let m = Machine::new();
        let h = m.home.path();
        write(h, "offline", "");
        let ada = h.join("AgentBundles/Ada Lovelace.ouro");
        std::fs::rename(&m.root, &ada).unwrap();
        write(
            &ada,
            "agent.json",
            r#"{"name":"Ada Lovelace","desk":false,"outward":{"provider":"anthropic","model":"m"},"inner":{"provider":"anthropic","model":"m"}}"#,
        );
        std::fs::copy(h.join("descriptor"), ada.join("state/daemon.json")).unwrap();
        let up = m.cli("up");
        assert!(up.to_string().contains("--agent 'Ada Lovelace'"), "{up}");
        if cfg!(target_os = "linux") {
            assert!(
                h.join(r"ouro-v2-daemon-Ada\x20Lovelace.service.enabled")
                    .exists()
            );
            assert!(
                h.join(r"ouro-v2-minder-Ada\x20Lovelace.timer.active")
                    .exists()
            );
        } else {
            assert!(
                h.join("Library/LaunchAgents/bot.ouro.v2.Ada Lovelace.plist")
                    .exists()
            );
            assert!(h.join("bot.ouro.v2.Ada Lovelace.minder.loaded").exists());
        }
    }

    #[test]
    fn up_finishes_installing_a_daemon_job_left_on_disk() {
        let m = Machine::new();
        let h = m.home.path();
        write(h, "offline", "");
        m.cli("up");
        std::fs::rename(m.root.join("state/daemon.json"), h.join("old")).unwrap();
        let unloaded = if cfg!(target_os = "macos") {
            "bot.ouro.v2.Ada.loaded"
        } else {
            std::fs::rename(
                h.join("ouro-v2-daemon-Ada.service.active"),
                h.join("inactive"),
            )
            .unwrap();
            "ouro-v2-daemon-Ada.service.enabled"
        };
        std::fs::rename(h.join(unloaded), h.join("not-loaded")).unwrap();
        let up = m.cli("up");
        assert_eq!(up["data"]["already_running"], false, "{up}");
        assert!(h.join(unloaded).exists() && m.root.join("state/daemon.json").exists());
    }

    #[test]
    fn a_new_agent_has_a_backup_before_its_first_goodbye() {
        let m = Machine::new();
        let h = m.home.path();
        write(&m.root, "psyche/SOUL.md", "Private edits after hatch.");
        let up = m.cli("up");
        assert!(up.to_string().contains(&format!("alice/{NAME}")), "{up}");
        let files = Command::new("/usr/bin/git")
            .current_dir(h.join("copy.git"))
            .args(["ls-tree", "-r", "--name-only", "main"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(files.stdout).unwrap(),
            ".gitignore\nagent.json\nbundle-meta.json\npsyche/SOUL.md\n"
        );
        assert!(!m.root.join(".git").exists());
        let saved = Command::new("/usr/bin/git")
            .current_dir(h.join("copy.git"))
            .args(["show", "main:psyche/SOUL.md"])
            .output()
            .unwrap();
        assert_eq!(saved.stdout, b"Remember me.");
    }

    #[test]
    fn a_public_backup_is_refused() {
        let m = Machine::new();
        for visibility in ["public", "internal"] {
            m.visibility(visibility);
            let up = m.cli("up");
            assert!(up.to_string().contains("not private"), "{up}");
            assert!(!m.changes().contains("push"));
        }
    }

    #[test]
    fn a_private_repository_we_did_not_create_is_left_alone() {
        let m = Machine::new();
        let h = m.home.path();
        std::fs::create_dir(h.join("copy.git")).unwrap();
        write(
            h,
            "repo",
            &json!({
                "id":77,"owner":{"id":42},"full_name":format!("alice/{NAME}"),
                "visibility":"private","private":true,"description":"not ours"
            })
            .to_string(),
        );
        let up = m.cli("up");
        assert!(up.to_string().contains("different repository"), "{up}");
        assert!(!m.changes().contains("push"));
    }

    #[test]
    fn up_finishes_an_interrupted_backup_with_the_daemon_live() {
        let m = Machine::new();
        let h = m.home.path();
        write(h, "interrupt", "");
        let first = m.cli("up");
        assert!(first.to_string().contains("No confirmed backup"), "{first}");
        std::fs::rename(h.join("interrupt"), h.join("recovered")).unwrap();
        write(h, "switched", "");
        let other = m.cli("up");
        assert!(other.to_string().contains("gh auth switch"), "{other}");
        assert_eq!(m.changes().lines().filter(|l| *l == "push").count(), 1);
        std::fs::rename(h.join("switched"), h.join("restored")).unwrap();
        let next = m.cli("up");
        assert_eq!(next["data"]["already_running"], true);
        assert!(next.to_string().contains("Private backup"), "{next}");
        assert_eq!(m.changes().lines().filter(|l| *l == "create").count(), 1);
    }

    #[test]
    fn a_lost_push_reply_is_checked_without_a_second_upload() {
        let m = Machine::new();
        write(m.home.path(), "lost-reply", "");
        assert_eq!(m.cli("up")["data"]["first_backup"]["confirmed"], false);
        let again = m.cli("up");
        assert_eq!(again["data"]["first_backup"]["confirmed"], true, "{again}");
        assert_eq!(m.changes().lines().filter(|l| *l == "push").count(), 1);
    }

    #[test]
    fn an_older_bundle_gets_no_automatic_upload_or_replacement_job() {
        let m = Machine::new();
        let h = m.home.path();
        std::fs::rename(m.root.join("state/first-backup.json"), h.join("unused")).unwrap();
        std::fs::copy(h.join("descriptor"), m.root.join("state/daemon.json")).unwrap();
        let file = if cfg!(target_os = "macos") {
            "Library/LaunchAgents/bot.ouro.v2.Ada.plist"
        } else {
            ".config/systemd/user/ouro-v2-daemon-Ada.service"
        };
        write(h, file, "a job for another agent");
        let up = m.cli("up");
        assert_eq!(up["data"]["already_running"], true);
        // `hatch` passes this on.
        let startup = up["data"]["startup"].as_str().unwrap();
        assert!(
            startup.starts_with("Couldn't confirm automatic startup"),
            "{up}"
        );
        assert_eq!(
            std::fs::read_to_string(h.join(file)).unwrap(),
            "a job for another agent"
        );
        assert!(!h.join("copy.git").exists());
    }
}

/// `launchctl` and `plutil` here are stand-ins, first on PATH, so no job of this machine is touched.
#[cfg(unix)]
#[test]
fn down_unloads_the_agents_launchd_job_and_up_loads_it_again() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let exe = env!("CARGO_BIN_EXE_ouro-v2");
    let root = bundle(home, "synthetic");
    let b = root.to_str().unwrap();
    let args = json!({"ProgramArguments": [exe, "up", "--foreground", "--bundle", b]});
    let script = |name: &str, text: String| {
        let rel = format!("bin/{name}");
        write(home, &rel, &format!("#!/bin/sh\n{text}\n"));
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(home.join(rel), mode).unwrap();
    };
    script(
        "plutil",
        format!("case \"$*\" in *bot.ouro.v2.synthetic.plist) echo '{args}';; *) exit 1;; esac"),
    );
    let at = home.display();
    script(
        "launchctl",
        format!(
            "case \"$1 $2\" in\n\
             print\\ */bot.*) [ -f '{at}/loaded' ];;\n\
             bootout*) kill \"$(cat '{at}/loaded')\"; rm '{at}/loaded';;\n\
             bootstrap*) '{exe}' up --foreground --bundle '{b}' >/dev/null 2>&1 & echo $! > '{at}/loaded';;\n\
             esac"
        ),
    );
    let path = format!("{at}/bin:{}", std::env::var("PATH").unwrap());
    let ouro = |command: &str| -> Value {
        let out = Command::new(exe)
            .args([command, "--bundle", b, "--json"])
            .env("HOME", home)
            .env("PATH", &path)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = if out.stdout.is_empty() {
            out.stderr
        } else {
            out.stdout
        };
        serde_json::from_slice(&text).unwrap()
    };
    let running = || ouro("status")["data"]["daemon_running"] == true;
    let label = "bot.ouro.v2.synthetic";

    assert_eq!(ouro("up")["data"]["launch_agent"], label);
    assert!(home.join("loaded").exists() && running());

    let down = ouro("down");
    assert_eq!(down["data"]["was_running"], true, "{down}");
    assert_eq!(down["data"]["launch_agent"], label);
    assert!(!home.join("loaded").exists() && !running());
}

/// A service starts `up --foreground` directly. There is no background `up` to write the job.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn foreground_up_loads_the_minder_for_a_kept_bundle() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    struct Foreground(std::process::Child);
    impl Drop for Foreground {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let home = dir.path();
    let root = bundle(&home.join("AgentBundles"), "stand-in");
    let exe = std::fs::canonicalize(env!("CARGO_BIN_EXE_ouro-v2")).unwrap();
    std::os::unix::fs::symlink("/bin/ps", home.join("ps")).unwrap();
    let script = |name: &str, body: &str| {
        write(home, name, &format!("#!/bin/sh\n{body}\n"));
        std::fs::set_permissions(home.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    script("git", "exit 1");
    script("node", "exit 0");
    script("id", "echo 501");
    script("plutil", r#"[ "$2" = xml1 ] && /bin/cp "$5" "$4""#);
    script(
        "launchctl",
        r#"case "$1 $2" in
            "print gui/501/"*) exit 1 ;;
            "bootstrap gui/501") /bin/cp "$3" "$HOME/loaded" ;;
        esac"#,
    );
    script(
        "systemctl",
        // Like systemd, it names the file it loaded a unit from. `up` enables no timer without that.
        r#"units="$HOME/.config/systemd/user"
        case "$*" in
            "--user show --property=FragmentPath --value "*) [ ! -e "$units/$5" ] || echo "$units/$5" ;;
            "--user enable --now ouro-v2-minder-synthetic.timer")
                /bin/cp "$units/ouro-v2-minder-synthetic.service" "$HOME/loaded" ;;
        esac"#,
    );
    let up = || {
        let mut cmd = Command::new(&exe);
        cmd.args(["up", "--foreground", "--bundle"])
            .arg(&root)
            .env_clear()
            .env("HOME", home)
            .env("PATH", home)
            .stdin(Stdio::null());
        cmd
    };
    assert!(up().arg("--check").status().unwrap().success());
    assert!(!home.join("loaded").exists());
    let mut daemon = Foreground(up().spawn().unwrap());
    let start = Instant::now();
    let desc = loop {
        if let Some(desc) = ouro_daemon::read_descriptor(&root)
            && !ouro_daemon::control_api::Startup::in_progress(&root)
        {
            break desc;
        }
        assert!(daemon.0.try_wait().unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_millis(10));
    };
    let client = ouro_daemon::ControlClient::from_descriptor(&desc);
    client.health().unwrap();
    let loaded = std::fs::read_to_string(home.join("loaded")).expect("no minder was loaded");
    if cfg!(target_os = "macos") {
        let job: Value = serde_json::from_str(&loaded).unwrap();
        assert_eq!(
            job["ProgramArguments"],
            json!([exe, "mind", "--bundle", root])
        );
    } else {
        assert!(loaded.contains(&format!(
            "\"{}\" mind --bundle \"{}\"",
            exe.display(),
            root.display()
        )));
    }
    client.shutdown().unwrap();
}

/// It can't look there, so it must not say that all is well.
#[cfg(not(unix))]
#[test]
fn mind_says_it_does_not_work_here() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["mind", "--bundle", root.to_str().unwrap(), "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!out.status.success());
    assert_eq!(v["error"]["code"], "unsupported_target", "{v}");
}

/// The red to turn green in ourostack/ouroboros#3802: a throwaway daemon stopped with SIGSTOP
/// stayed frozen for ever. Its minder now brings it back on the third look.
#[cfg(unix)]
#[test]
fn a_daemon_frozen_with_sigstop_is_brought_back_by_its_minder() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "synthetic");
    let b = root.to_str().unwrap();
    let exe = env!("CARGO_BIN_EXE_ouro-v2");
    let ouro = |args: &[&str]| {
        let out = Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    /// Ends whatever the test leaves running: the frozen daemon, and the one after it.
    struct Cleanup(String, &'static str, String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = Command::new("kill").args(["-KILL", &self.0]).status();
            let _ = Command::new(self.1)
                .args(["down", "--bundle", &self.2])
                .stdin(Stdio::null())
                .output();
        }
    }
    assert_eq!(call(&["migrate-arc", "--bundle", b]).exit, EXIT_DONE);
    let up: Value = serde_json::from_str(&ouro(&["up", "--bundle", b, "--json"])).unwrap();
    assert_eq!(up["ok"], true, "{up}");
    let frozen = ouro_daemon::read_descriptor(&root).unwrap();
    let pid = frozen.pid.to_string();
    let _cleanup = Cleanup(pid.clone(), exe, b.to_string());
    let mind = || ouro(&["mind", "--bundle", b, "--wait", "1"]);
    assert_eq!(mind(), "", "a daemon that answers is left alone");

    assert!(
        Command::new("kill")
            .args(["-STOP", &pid])
            .status()
            .unwrap()
            .success()
    );
    // The minder remembers when it last looked; moving that back is a minute going by.
    let a_minute_later = || {
        let path = root.join("state/minder.json");
        let mut state: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        state["looked_ms"] = (state["looked_ms"].as_u64().unwrap() - 60_000).into();
        std::fs::write(&path, state.to_string()).unwrap();
    };
    assert!(mind().contains("frozen at look 1 of 3"));
    for _ in 0..3 {
        let said = mind();
        assert!(said.contains("not counted"), "{said}");
    }
    a_minute_later();
    assert!(mind().contains("frozen at look 2 of 3"));
    a_minute_later();
    let minder: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("state/minder.json")).unwrap())
            .unwrap();
    let since = minder["since_ms"].as_u64().unwrap();
    let third = mind();
    assert!(third.contains("a new daemon answers"), "{third}");
    let back = ouro_daemon::read_descriptor(&root).unwrap();
    // The agent hears that it froze and was restarted, not that something unknown ended it.
    let interruption = || {
        let status: Value =
            serde_json::from_str(&ouro(&["status", "--bundle", b, "--json"])).unwrap();
        status["data"]["last_interruption"].clone()
    };
    let last = interruption();
    assert_eq!(last["reason"], "frozen", "{last}");
    assert_eq!(last["frozen_since_ms"], since);
    let stopped = last["stopped_at_ms"].as_u64().unwrap();
    assert!(stopped >= since);
    assert_eq!(last["downtime_ms"], back.started_at_ms - stopped);
    let summary = last["summary"].as_str().unwrap();
    assert!(
        summary.contains("froze (") && summary.contains("frozen for at least "),
        "{summary}"
    );
    eprintln!("after a freeze: {summary}");
    let store = ouro_arc::ArcStore::open_for_status(&ouro_arc::bundle_db_path(&root))
        .unwrap()
        .unwrap();
    let told = store.list_scheduled_tasks().unwrap();
    // `status` adds the bundle to a command it names, so it can be pasted.
    let notice = summary.replace(&format!(" --bundle {b}"), "");
    assert_eq!(
        told.iter().filter(|t| t.prompt == notice).count(),
        1,
        "{told:#?}"
    );
    assert_ne!(back.pid, frozen.pid);
    assert!(
        ouro_daemon::ControlClient::from_descriptor(&back)
            .health()
            .is_ok()
    );
    assert_eq!(mind(), "", "the new daemon answers");

    // The note is about the first daemon only. Something else ends this one.
    assert!(
        Command::new("kill")
            .args(["-KILL", &back.pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let give_up = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while interruption()["restarted_at_ms"].is_u64() {
        assert!(std::time::Instant::now() < give_up, "it never went");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let last = interruption();
    assert!(last["reason"].is_null(), "{last}");
    let up: Value = serde_json::from_str(&ouro(&["up", "--bundle", b, "--json"])).unwrap();
    assert_eq!(up["ok"], true, "{up}");
    let back = ouro_daemon::read_descriptor(&root).unwrap();

    assert_eq!(call(&["down", "--bundle", b]).exit, EXIT_DONE);
    assert_eq!(mind(), "", "a daemon stopped on purpose stays stopped");
    assert!(ouro_daemon::read_descriptor(&root).is_none_or(|d| d.pid == back.pid));
    assert!(!ouro(&["status", "--bundle", b, "--json"]).contains("\"daemon_running\":true"));
}

/// The red to turn green in ourostack/ouroboros#4124: a throwaway agent got a setting its daemon
/// can't start with, and stayed cut off. The minder now puts the old setting back with the daemon
/// dead, and the agent answers. `launchctl`, `plutil` and `systemctl` are stand-ins, first on
/// PATH, so no job of this machine is touched.
#[cfg(unix)]
#[test]
fn the_undo_runs_with_the_daemon_dead() {
    use std::os::unix::fs::PermissionsExt;
    // A Mac's own temporary folder makes the daemon's socket path longer than macOS allows.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let home = dir.path().canonicalize().unwrap();
    let root = bundle(&home.join("AgentBundles"), "synthetic");
    let b = root.to_str().unwrap().to_owned();
    let exe = env!("CARGO_BIN_EXE_ouro-v2");
    let loaded = home.join("loaded").display().to_string();
    for (name, text) in [
        (
            "launchctl",
            format!(
                "case \"$1 $2\" in\n\
                 print\\ */bot.*.minder) [ -f '{loaded}' ];;\n\
                 print\\ */bot.*) exit 1;;\n\
                 bootout*) rm -f '{loaded}';;\n\
                 bootstrap*) touch '{loaded}';;\n\
                 esac"
            ),
        ),
        (
            "plutil",
            "case \"$2\" in json) exec cat \"$5\";; xml1) exec cp \"$5\" \"$4\";; esac".into(),
        ),
        (
            "systemctl",
            "unit=\"$HOME/.config/systemd/user/$5\"\n\
             case \"$*\" in\n\
             *is-enabled*) exit 1;;\n\
             *FragmentPath*) [ ! -f \"$unit\" ] || echo \"$unit\";;\n\
             esac"
                .into(),
        ),
    ] {
        let rel = format!("bin/{name}");
        write(&home, &rel, &format!("#!/bin/sh\n{text}\n"));
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(home.join(rel), mode).unwrap();
    }
    let path = format!("{}/bin:{}", home.display(), std::env::var("PATH").unwrap());
    let ouro = {
        let (home, root) = (home.clone(), root.clone());
        move |args: &[&str]| {
            let out = Command::new(exe)
                .args(args)
                .args(["--bundle", &b])
                .current_dir(&root)
                .env("HOME", &home)
                .env("PATH", &path)
                .env_remove("OURO_AGENT_HOME")
                .stdin(Stdio::null())
                .output()
                .unwrap();
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            format!("{}{}", text(&out.stdout), text(&out.stderr))
        }
    };
    /// Stops the daemon the test leaves running.
    struct Cleanup<F: Fn(&[&str]) -> String>(F);
    impl<F: Fn(&[&str]) -> String> Drop for Cleanup<F> {
        fn drop(&mut self) {
            (self.0)(&["down"]);
        }
    }
    let kept = Cleanup(ouro);
    let ouro = &kept.0;
    ouro(&["migrate-arc"]);
    let up = ouro(&["up", "--json"]);
    assert!(up.contains("\"ok\":true"), "{up}");
    let before = ouro_daemon::read_descriptor(&root).unwrap();

    let saved = root.join("state/agent.json.saved");
    std::fs::copy(root.join("agent.json"), saved).unwrap();
    let set = ouro(&[
        "undo-later",
        "cp state/agent.json.saved agent.json",
        "--what",
        "a new setting",
    ]);
    assert!(set.starts_with("Undo 1 is set."), "{set}");
    assert!(!set.contains("won't start or restart"), "{set}");
    assert_eq!(ouro(&["mind"]), "", "it isn't due yet");
    write(&root, "agent.json", "{\"name\":");
    let pid = before.pid.to_string();
    Command::new("kill").arg(&pid).status().unwrap();
    let running = || {
        let mut alive = Command::new("kill");
        let alive = alive.args(["-0", &pid]).stderr(Stdio::null());
        alive.status().unwrap().success()
    };
    for _ in 0..200 {
        if !running() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!running(), "the daemon goes when it is told to");
    let up = ouro(&["up", "--json"]);
    assert!(!up.contains("\"ok\":true"), "{up}");
    assert_eq!(
        ouro(&["mind"]),
        "",
        "it isn't due yet, and the agent is cut off"
    );

    // The due time moved back is the five minutes going by.
    let state = root.join("state/undo.json");
    let mut undos: Value = serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    undos["undos"][0]["due_ms"] = undos["undos"][0]["armed_ms"].clone();
    std::fs::write(&state, undos.to_string()).unwrap();
    let said = ouro(&["mind"]);
    assert!(said.contains("so it was undone (undo 1)"), "{said}");
    assert!(said.contains("a new one answers now"), "{said}");
    let back = ouro_daemon::read_descriptor(&root).unwrap();
    assert_ne!(back.pid, before.pid);
    let client = ouro_daemon::ControlClient::from_descriptor(&back);
    assert!(client.health().is_ok());
    let late = ouro(&["undo-later", "keep"]);
    assert!(late.contains("\"a new setting\" was undone at"), "{late}");
    let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    let told = store.list_scheduled_tasks().unwrap();
    assert!(
        told.iter()
            .any(|t| t.prompt.contains("\"a new setting\"") && t.prompt.contains("undone at")),
        "{told:?}"
    );

    std::fs::write(&state, "{").unwrap();
    let broken = ouro(&["mind", "--json"]);
    assert!(broken.contains("undo_failed"), "{broken}");

    // Nothing looks at an agent kept elsewhere, so no undo is promised for one.
    let elsewhere = bundle(&home.join("elsewhere"), "synthetic");
    let out = Command::new(exe)
        .args(["undo-later", "true", "--what", "x", "--bundle"])
        .arg(&elsewhere)
        .env("HOME", &home)
        .env_remove("OURO_AGENT_HOME")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("only an agent kept in"), "{said}");
    assert!(!elsewhere.join("state/undo.json").exists());
}

/// ourostack/ouroboros#5106: a Mac short of processor time and memory kept a working daemon from
/// answering, and its minder stopped it. This one runs only between the looks, on a machine whose
/// processors are all taken, so no look is ever answered in time. The one beside it never runs.
#[cfg(unix)]
#[test]
fn on_a_loaded_machine_a_starved_daemon_is_left_running_and_a_frozen_one_is_not() {
    struct Load(Vec<std::process::Child>);
    impl Drop for Load {
        fn drop(&mut self) {
            for busy in &mut self.0 {
                let _ = busy.kill();
                let _ = busy.wait();
            }
        }
    }
    struct Throwaway(PathBuf, ouro_daemon::DaemonDescriptor);
    impl Drop for Throwaway {
        fn drop(&mut self) {
            let _ = Command::new("kill")
                .args(["-KILL", &self.1.pid.to_string()])
                .status();
            let _ = ouro(&["down", "--bundle", self.0.to_str().unwrap()]);
        }
    }
    fn ouro(args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
    impl Throwaway {
        fn new(dir: &Path) -> Self {
            let root = bundle(dir, "synthetic");
            let b = root.to_str().unwrap();
            assert_eq!(call(&["migrate-arc", "--bundle", b]).exit, EXIT_DONE);
            let up: Value = serde_json::from_str(&ouro(&["up", "--bundle", b, "--json"])).unwrap();
            assert_eq!(up["ok"], true, "{up}");
            let desc = ouro_daemon::read_descriptor(&root).unwrap();
            Self(root, desc)
        }
        fn signal(&self, signal: &str) {
            let sent = Command::new("kill")
                .args([signal, &self.1.pid.to_string()])
                .status();
            assert!(sent.unwrap().success());
        }
        /// One look, which the minder takes for a minute after the last, however long this
        /// machine took between them.
        fn look(&self, wait: &str) -> String {
            let path = self.0.join("state/minder.json");
            if let Ok(text) = std::fs::read_to_string(&path) {
                let mut state: Value = serde_json::from_str(&text).unwrap();
                state["looked_ms"] =
                    (ouro_core::Clock::now_ms(&ouro_core::SystemClock) - 60_000).into();
                std::fs::write(&path, state.to_string()).unwrap();
            }
            ouro(&["mind", "--bundle", self.0.to_str().unwrap(), "--wait", wait])
        }
        /// Lets it run until it has written of its progress twice: the first may be of a moment
        /// before it was held.
        fn some_time(&self) {
            let wrote =
                || std::fs::read_to_string(self.0.join("state/progress.json")).unwrap_or_default();
            self.signal("-CONT");
            for _ in 0..2 {
                let (before, began) = (wrote(), Instant::now());
                while wrote() == before && began.elapsed() < Duration::from_secs(30) {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            self.signal("-STOP");
        }
        fn pid_now(&self) -> u32 {
            ouro_daemon::read_descriptor(&self.0).map_or(0, |desc| desc.pid)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let starved = Throwaway::new(&dir.path().join("starved"));
    let frozen = Throwaway::new(&dir.path().join("frozen"));
    let processors = std::thread::available_parallelism().map_or(2, |n| n.get());
    let load = Load(
        (0..processors)
            .map(|_| {
                Command::new("sh")
                    .args(["-c", "while :; do :; done"])
                    .spawn()
                    .unwrap()
            })
            .collect(),
    );
    starved.signal("-STOP");
    frozen.signal("-STOP");
    // Work a person waits for, which a stop would cut off.
    let client = ouro_daemon::ControlClient::from_descriptor(&starved.1);
    let asked = std::thread::spawn(move || client.post_message("desk", &json!({"message": "hi"})));
    let mut said = Vec::new();
    for look in 1..=4 {
        said.push(starved.look("1"));
        if look <= 3 {
            said.push(frozen.look("1"));
        }
        assert_eq!(
            starved.pid_now(),
            starved.1.pid,
            "it was stopped: {said:#?}"
        );
        starved.some_time();
    }
    assert!(said[2].contains("slow, not frozen"), "{said:#?}");
    assert!(said[5].contains("a new daemon answers"), "{said:#?}");
    assert_ne!(frozen.pid_now(), frozen.1.pid);
    drop(load);
    starved.signal("-CONT");
    let answer = asked.join().unwrap();
    assert!(answer.is_ok(), "{answer:?}");
    assert_eq!(starved.look("30"), "", "it answers again");
    assert_eq!(starved.pid_now(), starved.1.pid);
}

/// #5060: what `ouro-v2` says to run next works when it is pasted into any of the system's shells.
#[test]
fn a_suggested_command_runs_in_every_shell() {
    let folder = Path::new(env!("CARGO_BIN_EXE_ouro-v2")).parent().unwrap();
    let mut dirs = vec![folder.to_path_buf()];
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(dirs).unwrap();
    #[cfg(unix)]
    let shells: [(&str, &[&str], &str); 1] = [("sh", &[], "exit $?")];
    #[cfg(windows)]
    let shells: [(&str, &[&str], &str); 3] = [
        ("cmd", &["/D", "/Q"], "exit %errorlevel%"),
        (
            "powershell",
            &["-NoProfile", "-Command", "-"],
            "exit $LASTEXITCODE",
        ),
        (
            "pwsh",
            &["-NoProfile", "-Command", "-"],
            "exit $LASTEXITCODE",
        ),
    ];
    let paste = |(shell, args, end): (&str, &[&str], &str), command: &str| {
        let mut child = Command::new(shell)
            .args(args)
            .env("PATH", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut typed = child.stdin.take().unwrap();
        let line_end = if cfg!(windows) { "\r\n" } else { "\n" };
        let lines = format!("{command}{line_end}{end}{line_end}");
        std::io::Write::write_all(&mut typed, lines.as_bytes()).unwrap();
        drop(typed);
        let out = child.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        let problem = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{shell}: {command}\n{said}{problem}");
        said
    };
    // Short, because a Mac allows a socket 104 bytes of path.
    for name in ["agents", "my (b)"] {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join(name);
        std::fs::create_dir(&home).unwrap();
        let root = bundle(&home, "synthetic");
        let program = home.join(
            Path::new(env!("CARGO_BIN_EXE_ouro-v2"))
                .file_name()
                .unwrap(),
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ouro-v2"), &program).unwrap();
        #[cfg(windows)]
        std::fs::copy(env!("CARGO_BIN_EXE_ouro-v2"), &program).unwrap();

        let moved = call(&["migrate-arc", "--bundle", root.to_str().unwrap()]);
        assert_eq!(moved.exit, 0);
        let turn = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["run-turn", "--message", "hi", "--bundle"])
            .arg(&root)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&turn.stderr);
        let start = said.split("To start the daemon: `").nth(1).expect(&said);
        let start = start.split('`').next().unwrap();
        for shell in shells {
            let started = paste(shell, &format!("{start} --synthetic --json"));
            assert!(started.contains("synthetic"), "{start}: {started}");
            let down = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
                .args(["down", "--bundle"])
                .arg(&root)
                .status();
            assert!(down.unwrap().success());
            let version = format!("{} --version", ouro_core::ouro_cli::program_word(&program));
            assert!(paste(shell, &version).contains("ouro-v2"), "{version}");
            let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
                .args(["up", "--synthetic", "--json", "--bundle"])
                .arg(&root)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            let up: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert!(out.status.success(), "{up}");
            let next: Vec<&str> = up["next"]
                .as_array()
                .unwrap()
                .iter()
                .map(|step| step["command"].as_str().unwrap())
                .collect();
            let (status, down) = (next[0], next[1]);
            assert!(
                status.contains(" status ") && down.contains(" down "),
                "{up}"
            );
            println!("{}: {status}", shell.0);
            assert!(paste(shell, status).contains("synthetic"));
            assert!(paste(shell, down).contains("synthetic"));
        }
    }
}
