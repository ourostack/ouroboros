#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! The shell hands the bundle's owner-machine execution grant to the owner's turns (Family trust)
//! and to nobody else, and its description tells the agent what the grant adds.

use ouro_arc::ArcStore;
use ouro_core::exec::*;
use ouro_core::policy::OwnerExecution;
use ouro_hands::*;
use ouro_sandbox::{BackendKind, NetworkScope, Sandbox, SandboxSpec};
use serde_json::{Value, json};
use std::sync::Arc;

const EVERY_TRUST: [Trust; 4] = [
    Trust::Stranger,
    Trust::Acquaintance,
    Trust::Friend,
    Trust::Family,
];

struct Shell {
    tools: ShellTools,
    _work: tempfile::TempDir,
    _state: tempfile::TempDir,
}

fn shell(owner: Option<OwnerExecution>) -> Shell {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    let store = Arc::new(ArcStore::open(&state.path().join("state/ouro.db")).unwrap());
    let jobs = Arc::new(JobManager::new(
        store,
        Arc::clone(&sandbox),
        state.path().join("jobs"),
    ));
    let mut tools = ShellTools::new(
        work.path(),
        SandboxSpec::locked_down("workspace").network(NetworkScope::Deny),
        sandbox,
        jobs,
    );
    if let Some(owner) = owner {
        tools = tools.with_family_profile(FamilyShellProfile {
            owner_execution: owner,
            ..FamilyShellProfile::default()
        });
    }
    Shell {
        tools,
        _work: work,
        _state: state,
    }
}

fn shell_description(tools: &ShellTools) -> String {
    tools
        .descriptors()
        .into_iter()
        .find(|d| d.name == "shell")
        .unwrap()
        .description
}

fn run(tools: &ShellTools, trust: Trust, command: &str) -> (bool, Value) {
    let out = tools.execute(
        &ToolCall {
            id: "c1".into(),
            name: "shell".into(),
            input: json!({"command": command}),
        },
        &ToolContext {
            bundle_id: "b".into(),
            session_id: "s".into(),
            trust,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        },
    );
    let body = serde_json::from_str(&out.content).unwrap_or(Value::String(out.content));
    (out.is_error, body)
}

#[test]
fn only_the_owners_turns_receive_the_grant() {
    let s = shell(Some(OwnerExecution::FULL));
    for trust in EVERY_TRUST {
        let owner = s.tools.effective_spec(trust).owner;
        if trust == Trust::Family {
            assert_eq!(owner, OwnerExecution::FULL);
        } else {
            assert_eq!(owner, OwnerExecution::SANDBOXED, "{trust:?}");
        }
    }
}

#[test]
fn without_a_grant_everyone_stays_in_the_strict_sandbox() {
    for s in [shell(None), shell(Some(OwnerExecution::SANDBOXED))] {
        for trust in EVERY_TRUST {
            assert!(
                s.tools.effective_spec(trust).owner.is_sandboxed(),
                "{trust:?}"
            );
        }
    }
}

#[test]
fn the_description_says_what_the_grant_adds() {
    const NOTE: &str = "On this machine the owner's commands (Family trust) can also";
    for owner in [None, Some(OwnerExecution::SANDBOXED)] {
        let text = shell_description(&shell(owner).tools);
        assert!(!text.contains(NOTE), "{text}");
    }
    if !cfg!(target_os = "macos") {
        // Only the macOS sandbox applies the grant, so other hosts never claim it.
        let text = shell_description(&shell(Some(OwnerExecution::FULL)).tools);
        assert!(!text.contains(NOTE), "{text}");
        return;
    }
    let one = shell_description(
        &shell(Some(OwnerExecution {
            process_list: true,
            ..OwnerExecution::SANDBOXED
        }))
        .tools,
    );
    assert!(
        one.ends_with(&format!(
            "{NOTE} see other processes (ps, pgrep, top); writes and network keep their scope."
        )),
        "{one}"
    );
    let two = shell_description(
        &shell(Some(OwnerExecution {
            inherit_path: true,
            unrestricted_read: true,
            ..OwnerExecution::SANDBOXED
        }))
        .tools,
    );
    assert!(
        two.contains(&format!(
            "{NOTE} run tools from Homebrew and ~/.local/bin by name and read any file;"
        )),
        "{two}"
    );
    let all = shell_description(&shell(Some(OwnerExecution::FULL)).tools);
    assert!(
        all.contains(&format!(
            "{NOTE} see other processes (ps, pgrep, top), run tools from Homebrew and ~/.local/bin by name, read any file, and use the owner's login Keychain (gh, hey);"
        )),
        "{all}"
    );
}

#[test]
fn a_family_turn_lists_processes_and_a_friend_turn_cannot() {
    let s = shell(Some(OwnerExecution {
        process_list: true,
        ..OwnerExecution::SANDBOXED
    }));
    let strict = s.tools.effective_spec(Trust::Friend);
    let on_seatbelt = Sandbox::detect()
        .select(&strict)
        .is_ok_and(|sel| sel.backend == BackendKind::Seatbelt);
    if !on_seatbelt {
        return;
    }
    let (failed, body) = run(&s.tools, Trust::Family, "ps -p 1 -o pid=");
    assert!(!failed, "{body}");
    assert_eq!(body["exit_code"], 0, "{body}");
    assert_eq!(body["stdout"].as_str().map(str::trim), Some("1"), "{body}");

    let (failed, body) = run(&s.tools, Trust::Friend, "ps -p 1 -o pid=");
    assert!(failed, "a Friend turn must not list processes: {body}");
    assert_ne!(body["exit_code"], 0, "{body}");
}
