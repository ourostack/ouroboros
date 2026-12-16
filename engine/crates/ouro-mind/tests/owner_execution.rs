#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! `agent.json` `shell.ownerExecution`: the strict sandbox by default, presets and explicit
//! flags when the owner opts in, and fail-closed warnings for anything else.

mod common;

use common::*;
use ouro_core::policy::OwnerExecution;
use ouro_mind::diagnostics::codes;
use ouro_mind::{Bundle, RepairActor, Severity, ShellConfig};
use serde_json::{Value, json};
use tempfile::tempdir;

fn load(shell: Option<Value>) -> (tempfile::TempDir, Bundle) {
    let dir = tempdir().unwrap();
    let root = dir.path().join("owner.ouro");
    let mut agent = agent_json();
    if let Some(shell) = shell {
        agent["shell"] = shell;
    }
    v1_bundle(&root, &agent);
    let bundle = Bundle::load(&root).unwrap();
    (dir, bundle)
}

fn owner(shell: Value) -> OwnerExecution {
    load(Some(shell)).1.agent.shell.owner_execution
}

fn shell_warnings(b: &Bundle) -> Vec<String> {
    b.diagnostics()
        .iter()
        .filter(|d| d.code == codes::SHELL_CONFIG_INVALID)
        .map(|d| d.message.clone())
        .collect()
}

#[test]
fn absent_or_null_keeps_the_strict_sandbox() {
    let (_d, b) = load(None);
    assert_eq!(b.agent.shell.owner_execution, OwnerExecution::SANDBOXED);
    assert_eq!(b.agent.shell, ShellConfig::default());

    let (_d, b) = load(Some(json!({"ownerExecution": null})));
    assert_eq!(b.agent.shell.owner_execution, OwnerExecution::SANDBOXED);
    assert!(shell_warnings(&b).is_empty());
}

#[test]
fn presets_name_exactly_what_they_grant() {
    assert_eq!(
        owner(json!({"ownerExecution": "sandboxed"})),
        OwnerExecution::SANDBOXED
    );
    assert_eq!(
        owner(json!({"ownerExecution": "full"})),
        OwnerExecution::FULL
    );
    let read_only = OwnerExecution {
        unrestricted_read: true,
        ..OwnerExecution::SANDBOXED
    };
    for spelling in [
        "unrestricted_read",
        "unrestrictedRead",
        " Unrestricted-Read ",
    ] {
        assert_eq!(
            owner(json!({"ownerExecution": spelling})),
            read_only,
            "{spelling}"
        );
    }
    // The snake_case key works like the camelCase one.
    assert_eq!(
        owner(json!({"owner_execution": "full"})),
        OwnerExecution::FULL
    );
}

#[test]
fn explicit_flags_grant_each_capability_on_its_own() {
    assert_eq!(
        owner(json!({"ownerExecution": {"allowProcessList": true, "inheritPath": true}})),
        OwnerExecution {
            process_list: true,
            inherit_path: true,
            unrestricted_read: false,
            keychain: false,
        }
    );
    assert_eq!(
        owner(json!({"ownerExecution": {"unrestricted_read": true, "inherit_path": false}})),
        OwnerExecution {
            unrestricted_read: true,
            ..OwnerExecution::SANDBOXED
        }
    );
    assert_eq!(
        owner(json!({"ownerExecution": {"allow_process_list": true, "unrestrictedRead": null}})),
        OwnerExecution {
            process_list: true,
            ..OwnerExecution::SANDBOXED
        }
    );
    for spelling in ["allowKeychain", "allow_keychain"] {
        assert_eq!(
            owner(json!({"ownerExecution": {spelling: true}})),
            OwnerExecution {
                keychain: true,
                ..OwnerExecution::SANDBOXED
            },
            "{spelling}"
        );
    }
    // An empty object grants nothing.
    assert_eq!(
        owner(json!({"ownerExecution": {}})),
        OwnerExecution::SANDBOXED
    );
}

#[test]
fn opting_in_makes_the_shell_config_differ_from_the_default() {
    // The daemon attaches the Family profile only when the shell config is not the default.
    let (_d, b) = load(Some(json!({"ownerExecution": "full"})));
    assert_ne!(b.agent.shell, ShellConfig::default());
    assert!(shell_warnings(&b).is_empty(), "{:?}", shell_warnings(&b));
}

#[test]
fn unrecognized_presets_fail_closed_with_a_fix() {
    let (_d, b) = load(Some(json!({"ownerExecution": "root"})));
    assert_eq!(b.agent.shell.owner_execution, OwnerExecution::SANDBOXED);
    let diag = b.diagnostic(codes::SHELL_CONFIG_INVALID).unwrap();
    assert_eq!(diag.severity, Severity::Warning);
    assert_eq!(diag.actor, RepairActor::AgentRunnable);
    assert!(diag.message.contains("`root`"), "{}", diag.message);
    assert!(diag.message.contains("strict sandbox"), "{}", diag.message);
    assert!(diag.repair.contains("\"full\""), "{}", diag.repair);
    assert!(diag.repair.contains("allowProcessList"), "{}", diag.repair);
}

#[test]
fn wrong_types_fail_closed_flag_by_flag() {
    for shape in [json!(true), json!(1), json!(["full"])] {
        let (_d, b) = load(Some(json!({"ownerExecution": shape})));
        assert_eq!(b.agent.shell.owner_execution, OwnerExecution::SANDBOXED);
        let warnings = shell_warnings(&b);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("preset name or an object"),
            "{warnings:?}"
        );
    }

    // A flag that is not a boolean stays off; the valid flags beside it still apply.
    let (_d, b) = load(Some(json!({
        "ownerExecution": {"allowProcessList": "yes", "inheritPath": true}
    })));
    assert_eq!(
        b.agent.shell.owner_execution,
        OwnerExecution {
            inherit_path: true,
            ..OwnerExecution::SANDBOXED
        }
    );
    let warnings = shell_warnings(&b);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("`shell.ownerExecution.allowProcessList` must be true or false"),
        "{warnings:?}"
    );
}

#[test]
fn unknown_flags_are_named_and_ignored() {
    let (_d, b) = load(Some(json!({
        "ownerExecution": {"allowProcessList": true, "writeAnywhere": true}
    })));
    assert_eq!(
        b.agent.shell.owner_execution,
        OwnerExecution {
            process_list: true,
            ..OwnerExecution::SANDBOXED
        }
    );
    let warnings = shell_warnings(&b);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("`shell.ownerExecution.writeAnywhere` is not a known setting"),
        "{warnings:?}"
    );
}

#[test]
fn owner_execution_sits_beside_the_other_family_settings() {
    let extra = tempdir().unwrap();
    let (_d, b) = load(Some(json!({
        "familyNetwork": "loopback",
        "extraReadRoots": [extra.path().to_string_lossy()],
        "ownerExecution": {"allowProcessList": true}
    })));
    assert_eq!(
        b.agent.shell.extra_read_roots,
        vec![extra.path().to_string_lossy().into_owned()]
    );
    assert!(b.agent.shell.owner_execution.process_list);
    assert!(shell_warnings(&b).is_empty(), "{:?}", shell_warnings(&b));

    // A `shell` that is not an object names every setting it accepts.
    let (_d, b) = load(Some(json!("full")));
    assert_eq!(b.agent.shell, ShellConfig::default());
    let diag = b.diagnostic(codes::SHELL_CONFIG_INVALID).unwrap();
    assert!(diag.repair.contains("ownerExecution"), "{}", diag.repair);
}
