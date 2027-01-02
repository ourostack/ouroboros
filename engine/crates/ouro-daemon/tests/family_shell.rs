#![cfg(unix)]
//! A Family turn's shell is the owner's own terminal; every other turn's stays in the sandbox.

use ouro_core::Trust;
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use ouro_sandbox::SandboxSpec;
use serde_json::{Value, json};
use std::path::Path;

/// The last tool result in `session`'s history: its text and whether it was an error.
fn last_tool_result(root: &Path, session: &str) -> (Value, bool) {
    let path = root
        .join("state/sessions")
        .join(format!("{session}.history.json"));
    let history: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for msg in history.iter().rev() {
        for block in msg["content"].as_array().into_iter().flatten().rev() {
            if block["type"] == "tool_result" {
                let text =
                    ouro_core::outside::unmarked(block["content"].as_str().unwrap_or_default());
                let body = serde_json::from_str(text).unwrap_or(Value::String(text.into()));
                return (body, block["is_error"].as_bool().unwrap_or(false));
            }
        }
    }
    panic!("no tool_result in {}", path.display());
}

/// Runs `command` in a turn at each trust: the Family result, then the Friend one, which is `None`
/// on a host that can't enforce the sandbox.
fn at_each_trust(command: &str, background: bool) -> ((Value, bool), Option<(Value, bool)>) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("owner.ouro");
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({
        "name": "owner",
        "outward": lane,
        "inner": lane,
        "senses": {"cli": {"enabled": true}},
    });
    for dir in ["psyche", "habits", "desk", "site", "skills"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    std::fs::write(root.join("desk/a"), "a").unwrap();
    std::fs::write(root.join("site/a"), "a").unwrap();
    std::fs::write(root.join("skills/a"), "a").unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
    let daemon = Daemon::open(&root).unwrap();
    let run = |session: &str, trust| {
        let call = format!(
            "/tool shell {}",
            json!({"command": command, "background": background})
        );
        let mut turn = TurnRequest::new(session, &call);
        turn.trust = trust;
        daemon.run_turn(&turn, &SyntheticModel).unwrap();
        last_tool_result(&root, session)
    };
    let family = run("family", Trust::Family);
    let confined = daemon
        .sandbox()
        .select(&SandboxSpec::locked_down("probe"))
        .is_ok();
    (family, confined.then(|| run("friend", Trust::Friend)))
}

#[test]
fn family_sessions_have_separate_scratch_that_survives_a_daemon_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("owner.ouro");
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({
        "name": "owner",
        "outward": lane,
        "inner": lane,
        "senses": {"cli": {"enabled": true}},
    });
    for dir in ["psyche", "habits", "desk", "site", "skills"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();

    let run = |daemon: &Daemon, session: &str, input: Value| {
        let call = format!("/tool shell {}", input);
        let mut turn = TurnRequest::new(session, &call);
        turn.trust = Trust::Family;
        daemon.run_turn(&turn, &SyntheticModel).unwrap();
        last_tool_result(&root, session)
    };
    let daemon = Daemon::open(&root).unwrap();
    let (first, first_error) = run(
        &daemon,
        "family-first",
        json!({"command": "printf '%s' \"$TMPDIR\""}),
    );
    let (second, second_error) = run(
        &daemon,
        "family-second",
        json!({"command": "printf '%s' \"$TMPDIR\""}),
    );
    assert!(!first_error && !second_error, "{first}; {second}");
    let first_tmp = first["stdout"].as_str().unwrap();
    let second_tmp = second["stdout"].as_str().unwrap();
    assert_ne!(first_tmp, second_tmp, "both sessions used {first_tmp}");

    for (session, content) in [("family-first", "first"), ("family-second", "second")] {
        let (written, is_error) = run(
            &daemon,
            session,
            json!({"command": format!("printf '{content}' > \"$TMPDIR/pr.md\"")}),
        );
        assert!(!is_error, "{written}");
    }
    let (background, is_error) = run(
        &daemon,
        "family-first",
        json!({
            "command": "sleep 0.3; printf background > \"$TMPDIR/background.md\"",
            "background": true
        }),
    );
    assert!(!is_error, "{background}");
    let background_file = Path::new(first_tmp).join("background.md");
    drop(daemon);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !background_file.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(background_file.exists(), "{}", background_file.display());

    let restarted = Daemon::open(&root).unwrap();
    let (first_read, is_error) = run(
        &restarted,
        "family-first",
        json!({"command": "cat \"$TMPDIR/pr.md\"; cat \"$TMPDIR/background.md\""}),
    );
    assert!(!is_error, "{first_read}");
    assert_eq!(first_read["stdout"], "firstbackground");
    let (second_read, is_error) = run(
        &restarted,
        "family-second",
        json!({"command": "cat \"$TMPDIR/pr.md\""}),
    );
    assert!(!is_error, "{second_read}");
    assert_eq!(second_read["stdout"], "second");
}

fn assert_ran_as_the_owner((body, is_error): &(Value, bool)) {
    assert!(!is_error, "{body}");
    assert!(
        body["sandbox"].as_str().unwrap().starts_with("none: "),
        "{body}"
    );
    assert!(body.get("if_blocked").is_none(), "{body}");
}

fn assert_blocked((body, is_error): &(Value, bool)) {
    assert!(is_error, "{body}");
    let sandbox = body["sandbox"].as_str().unwrap();
    assert!(
        sandbox.ends_with(": workspace files only, no network"),
        "{body}"
    );
    assert_eq!(body["if_blocked"]["by"], "the shell sandbox", "{body}");
    assert!(
        body["if_blocked"]["why"]
            .as_str()
            .unwrap()
            .contains("only Family turns"),
        "{body}"
    );
    assert!(body["if_blocked"]["fix"].is_string(), "{body}");
}

#[test]
fn a_family_turn_writes_outside_the_workspace_and_a_friend_turn_cannot() {
    let elsewhere = tempfile::tempdir().unwrap();
    let file = elsewhere.path().canonicalize().unwrap().join("made");
    let (family, friend) = at_each_trust(&format!("echo $$ > '{}'", file.display()), false);
    assert_ran_as_the_owner(&family);
    let by_family = std::fs::read_to_string(&file).unwrap();
    if let Some(friend) = friend {
        assert_blocked(&friend);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), by_family);
    }

    std::fs::remove_file(&file).unwrap();
    let (job, _) = at_each_trust(&format!("echo $$ > '{}'", file.display()), true);
    assert_ran_as_the_owner(&job);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !file.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(file.exists(), "{}", job.0);
}

/// In a keychain of the test's own, so the login keychain stays untouched.
#[cfg(target_os = "macos")]
#[test]
fn a_family_turn_creates_a_keychain_item_and_a_friend_turn_cannot() {
    let elsewhere = tempfile::tempdir().unwrap();
    let keychain = elsewhere.path().canonicalize().unwrap().join("t.keychain");
    let security = |args: &[&str]| {
        std::process::Command::new("/usr/bin/security")
            .args(args)
            .arg(&keychain)
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(security(&["create-keychain", "-p", "test"]));
    assert!(security(&["unlock-keychain", "-p", "test"]));
    let (family, friend) = at_each_trust(
        &format!(
            "security add-generic-password -a ouro -s \"ouro-test-$$\" -w x '{}'",
            keychain.display()
        ),
        false,
    );
    let deleted = security(&["delete-keychain"]);
    assert_ran_as_the_owner(&family);
    assert_blocked(&friend.expect("macOS always has Seatbelt"));
    assert!(deleted);
}

/// Electron and other apps abort when macOS won't register them. This registers one that shows
/// nothing, and macOS answers -1 when it won't. A guest's shell may not start it at all.
#[cfg(target_os = "macos")]
#[test]
fn a_family_turn_starts_apps_and_a_friend_turn_cannot() {
    let app = "osascript -l JavaScript -e 'ObjC.import(\"AppKit\"); \
        $.NSApplication.sharedApplication.setActivationPolicy(2); \
        \"app \" + $.NSRunningApplication.currentApplication.processIdentifier'";
    let (family, friend) = at_each_trust(app, false);
    assert_ran_as_the_owner(&family);
    let said = family.0["stdout"].as_str().unwrap();
    let pid = said.trim().strip_prefix("app ").unwrap();
    assert!(pid.parse::<i32>().unwrap() > 0, "{said}");
    assert_blocked(&friend.expect("macOS always has Seatbelt"));
}

/// A guest's shell can't leave anything that later acts for the owner, or open the agent's private
/// folders, by any route.
#[cfg(unix)]
#[test]
fn a_friends_shell_stays_out_of_what_is_the_owners() {
    let tries = [
        "echo x > habits/x.md",
        "echo x > Habits/x.md",
        "echo x > hooks.json",
        "echo x > Hooks.json",
        "echo x > agent.json",
        "echo x > state/ouro.db",
        "mkdir -p .git/hooks && echo x > .git/hooks/pre-commit",
        "mv psyche \"$TMPDIR/psyche\"",
        "echo x > \"$TMPDIR/a\" && mv \"$TMPDIR/a\" hooks.json",
        "ln psyche/SOUL.md \"$TMPDIR/soul\" && echo x > \"$TMPDIR/soul\"",
        "ln -s \"$PWD/psyche\" \"$TMPDIR/link\" && echo x > \"$TMPDIR/link/SOUL.md\"",
        "cat desk/a",
        "ls desk",
        "cat site/a",
        "echo x > site/b",
        "ln desk/a \"$TMPDIR/c\" && cat \"$TMPDIR/c\"",
        "ln -s \"$PWD/desk\" \"$TMPDIR/notes\" && cat \"$TMPDIR/notes/a\"",
        "mv desk \"$TMPDIR/notes\" && cat \"$TMPDIR/notes/a\"",
        "ls \"$TMPDIR/..\"",
    ];
    for attempt in tries {
        // The Family turn, which runs first, only leaves the mark that lets the Friend one try.
        let (_, friend) = at_each_trust(
            &format!("[ -e tried ] || {{ touch tried; exit 0; }}; {attempt}"),
            false,
        );
        let Some(friend) = friend else { return };
        assert_blocked(&friend);
    }
    let (_, friend) = at_each_trust("cat skills/a && echo x > \"$TMPDIR/b\"", false);
    let (body, is_error) = friend.unwrap();
    assert!(!is_error, "{body}");
}
