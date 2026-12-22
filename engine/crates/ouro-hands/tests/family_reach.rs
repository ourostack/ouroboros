//! The file tools and the shell's `cwd` reach the whole machine in a Family turn and only the
//! workspace below it.

use ouro_core::exec::*;
use ouro_hands::*;
use serde_json::{Value, json};
use std::path::Path;

fn run(tools: &dyn ToolExecutor, trust: Trust, name: &str, input: Value) -> ToolOutcome {
    tools.execute(
        &ToolCall {
            id: "c1".into(),
            name: name.into(),
            input,
        },
        &ToolContext {
            bundle_id: "b".into(),
            session_id: "s".into(),
            trust,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        },
    )
}

/// Every file tool aimed at `outside`, a folder holding `note.txt` with the line `one`.
fn calls(outside: &Path) -> Vec<(&'static str, Value)> {
    let at = |name: &str| outside.join(name).to_string_lossy().into_owned();
    let patch = format!(
        "*** Begin Patch\n*** Add File: {}\n+hi\n*** End Patch",
        at("patched.txt")
    );
    vec![
        ("read_file", json!({"path": at("note.txt")})),
        ("grep", json!({"pattern": "one", "path": at("note.txt")})),
        ("write_file", json!({"path": at("new.txt"), "content": "x"})),
        (
            "edit_file",
            json!({"path": at("note.txt"), "old": "one", "new": "two"}),
        ),
        ("apply_patch", json!({"patch": patch})),
        ("view_image", json!({"path": at("dot.gif")})),
    ]
}

#[test]
fn family_turns_reach_any_file_and_others_are_told_why_not() {
    let work = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere.path().canonicalize().unwrap();
    std::fs::write(outside.join("note.txt"), "one\n").unwrap();
    std::fs::write(outside.join("dot.gif"), b"GIF89a\x01\0\x01\0\0\0\0;").unwrap();
    let (fs, patch, vision) = (
        FsTools::new(work.path()),
        PatchTools::new(work.path()),
        VisionTools::new(work.path()),
    );
    let tool = |name: &str| -> &dyn ToolExecutor {
        match name {
            "apply_patch" => &patch,
            "view_image" => &vision,
            _ => &fs,
        }
    };
    for (name, input) in calls(&outside) {
        let refused = run(tool(name), Trust::Friend, name, input);
        assert!(refused.is_error, "{name}: {}", refused.content);
        for part in ["outside the workspace", "Friend-trust", "Fix: "] {
            assert!(
                refused.content.contains(part),
                "{name}: {}",
                refused.content
            );
        }
    }
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 2);
    for (name, input) in calls(&outside) {
        let done = run(tool(name), Trust::Family, name, input);
        assert!(!done.is_error, "{name}: {}", done.content);
    }
    let note = std::fs::read_to_string(outside.join("note.txt")).unwrap();
    assert_eq!(note, "two\n");
    assert!(outside.join("new.txt").is_file() && outside.join("patched.txt").is_file());
}

#[test]
fn a_leading_tilde_is_the_home_folder() {
    let work = tempfile::tempdir().unwrap();
    let fs = FsTools::new(work.path());
    let missing = json!({"path": "~/ouro-no-such-file"});
    let family = run(&fs, Trust::Family, "read_file", missing.clone()).content;
    assert!(!family.contains("outside the workspace"), "{family}");
    let friend = run(&fs, Trust::Friend, "read_file", missing).content;
    assert!(friend.contains("outside the workspace"), "{friend}");
}
