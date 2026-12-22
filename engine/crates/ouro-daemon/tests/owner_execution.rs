#![cfg(unix)]
//! `shell.ownerExecution` in `agent.json` reaches the shell of the owner's turns through the
//! daemon, and only theirs.

use ouro_core::Trust;
use ouro_core::policy::OwnerExecution;
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use ouro_mind::ShellConfig;
use ouro_sandbox::{BackendKind, SandboxSpec};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn bundle(dir: &Path, shell: Value) -> PathBuf {
    let root = dir.join("owner.ouro");
    let cfg = json!({
        "name": "owner",
        "outward": {"provider": "synthetic", "model": "synthetic-1"},
        "inner": {"provider": "synthetic", "model": "synthetic-1"},
        "senses": {"cli": {"enabled": true}},
        "shell": shell,
    });
    write(&root, ".gitignore", "state/\n");
    write(&root, "agent.json", &cfg.to_string());
    write(&root, "psyche/SOUL.md", "Keep promises.");
    root
}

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
                let text = block["content"].as_str().unwrap_or_default();
                let body = serde_json::from_str(text).unwrap_or(Value::String(text.into()));
                return (body, block["is_error"].as_bool().unwrap_or(false));
            }
        }
    }
    panic!("no tool_result in {}", path.display());
}

#[test]
fn the_bundle_grant_becomes_the_shell_profile() {
    let config = ShellConfig {
        owner_execution: OwnerExecution::FULL,
        ..ShellConfig::default()
    };
    let profile = ouro_daemon::hands::tools::family_shell_profile(&config);
    assert_eq!(profile.owner_execution, OwnerExecution::FULL);
    let strict = ouro_daemon::hands::tools::family_shell_profile(&ShellConfig::default());
    assert!(strict.owner_execution.is_sandboxed());
}

#[test]
fn an_owner_turn_lists_processes_and_a_friend_turn_cannot() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        json!({"ownerExecution": {"allowProcessList": true}}),
    );
    let daemon = Daemon::open(&root).unwrap();
    assert!(daemon.bundle().agent.shell.owner_execution.process_list);
    let on_seatbelt = daemon
        .sandbox()
        .select(&SandboxSpec::locked_down("probe"))
        .is_ok_and(|sel| sel.backend == BackendKind::Seatbelt);
    if !on_seatbelt {
        return;
    }
    // `ps` alone, with no pipe that would hide its exit code.
    let command = r#"/tool shell {"command":"ps -p 1 -o pid="}"#;

    let mut owner_turn = TurnRequest::new("owner-family", command);
    owner_turn.trust = Trust::Family;
    daemon.run_turn(&owner_turn, &SyntheticModel).unwrap();
    let (body, is_error) = last_tool_result(&root, "owner-family");
    assert!(!is_error, "{body}");
    assert_eq!(body["exit_code"], 0, "{body}");
    assert_eq!(body["stdout"].as_str().map(str::trim), Some("1"), "{body}");

    let friend_turn = TurnRequest::new("owner-friend", command);
    daemon.run_turn(&friend_turn, &SyntheticModel).unwrap();
    let (body, is_error) = last_tool_result(&root, "owner-friend");
    assert!(is_error, "a Friend turn must not list processes: {body}");
    assert_ne!(body["exit_code"], 0, "{body}");
    assert!(
        body["stderr"]
            .as_str()
            .is_some_and(|e| e.contains("Operation not permitted")),
        "{body}"
    );
}

/// `mktemp` finds its folder through the login session under the full grant and through `TMPDIR`
/// without it, and Desk's `mkdtemp` reads `TMPDIR`: all of them must land in the bundle.
#[test]
fn temp_files_land_in_the_bundle_at_every_trust() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), json!({"ownerExecution": "full"}));
    let daemon = Daemon::open(&root).unwrap();
    if daemon
        .sandbox()
        .select(&SandboxSpec::locked_down("probe"))
        .is_err()
    {
        return;
    }
    let command =
        r#"/tool shell {"command":"mktemp -d && mktemp -d \"$TMPDIR/desk-finish-XXXXXX\""}"#;
    for (session, trust) in [("tmp-friend", Trust::Friend), ("tmp-owner", Trust::Family)] {
        let mut turn = TurnRequest::new(session, command);
        turn.trust = trust;
        daemon.run_turn(&turn, &SyntheticModel).unwrap();
        let (body, is_error) = last_tool_result(&root, session);
        assert!(!is_error, "{trust:?}: {body}");
        let temp = root.join("state/tmp").canonicalize().unwrap();
        let made: Vec<_> = body["stdout"].as_str().unwrap().lines().collect();
        assert_eq!(made.len(), 2, "{trust:?}: {body}");
        for path in made {
            let path = std::path::Path::new(path).canonicalize().unwrap();
            assert_eq!(path.parent(), Some(temp.as_path()), "{trust:?}: {body}");
        }
    }
}

/// With no `shell` config, the owner's turns write wherever the owner's account can, by command
/// and by background job, and a Friend's turn writes nowhere outside the workspace.
#[test]
fn an_owner_turn_writes_anywhere_without_config_and_a_friend_turn_cannot() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), Value::Null);
    let daemon = Daemon::open(&root).unwrap();
    if daemon
        .sandbox()
        .select(&SandboxSpec::locked_down("probe"))
        .is_err()
    {
        return;
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let name = format!("ouro-owner-write-{}", std::process::id());
    for (n, parent) in ["Library/Application Support", "orca/workspaces"]
        .into_iter()
        .enumerate()
    {
        // The folder's nearest existing ancestor, so the test leaves nothing behind.
        let mut parent = home.join(parent);
        while !parent.is_dir() {
            parent.pop();
        }
        let made = parent.join(&name);
        let command = format!("mkdir '{0}' && echo ok > '{0}/x'", made.display());
        let run = |session: String, trust, background: bool| {
            let call = json!({"command": command, "background": background});
            let mut turn = TurnRequest::new(&session, &format!("/tool shell {call}"));
            turn.trust = trust;
            daemon.run_turn(&turn, &SyntheticModel).unwrap();
            last_tool_result(&root, &session)
        };

        let (body, is_error) = run(format!("friend-{n}"), Trust::Friend, false);
        assert!(is_error && !made.exists(), "{body}");

        let (body, is_error) = run(format!("owner-{n}"), Trust::Family, false);
        let wrote = std::fs::read_to_string(made.join("x"));
        let _ = std::fs::remove_dir_all(&made);
        assert!(!is_error, "{body}");
        assert_eq!(wrote.unwrap(), "ok\n");

        run(format!("owner-job-{n}"), Trust::Family, true);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !made.join("x").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let wrote = made.join("x").exists();
        let _ = std::fs::remove_dir_all(&made);
        assert!(
            wrote,
            "the background job wrote nothing to {}",
            made.display()
        );
    }
}
