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
            room_bytes: None,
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
    image::RgbImage::new(1, 1)
        .save(outside.join("dot.gif"))
        .unwrap();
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

/// A bundle's habits, hooks, friends and the like act for the owner, so only Family changes them.
#[test]
fn only_family_writes_what_acts_for_the_owner() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    let (bundle, repo) = (home.join("a.ouro"), home.join("repo"));
    for dir in [bundle.join("habits"), bundle.join("desk"), repo.clone()] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(bundle.join("agent.json"), "{}").unwrap();
    let place = |root: &Path| Place::new(root, &bundle, None);
    let write = |root: &Path, trust, path: &str| {
        let patch = format!("*** Begin Patch\n*** Add File: {path}\n+x\n*** End Patch");
        let patched = run(
            &PatchTools::new(place(root)),
            trust,
            "apply_patch",
            json!({"patch": patch}),
        );
        let input = json!({"path": path, "content": "x"});
        let written = run(&FsTools::new(place(root)), trust, "write_file", input);
        assert_eq!(
            patched.is_error, written.is_error,
            "{path}: {}",
            patched.content
        );
        written
    };
    for path in [
        "agent.json",
        "habits/x.md",
        "Habits/x.md",
        "habit\u{17f}/x.md",
        "friends/me.json",
        ".git/hooks/pre-commit",
        "psyche/TACIT.md",
        "state/ouro.db",
        "desk/../habits/x.sh",
    ] {
        let nested = format!("a.ouro/{path}");
        for trust in [Trust::Friend, Trust::Own] {
            let refused = write(&bundle, trust, path);
            assert!(refused.is_error, "{path}");
            for says in ["needs Family trust", "Fix: "] {
                assert!(refused.content.contains(says), "{}", refused.content);
            }
            // Its own work is told where it can change who it is; a guest's turn isn't.
            assert_eq!(
                refused.content.contains("still yours to change"),
                trust == Trust::Own && path == "psyche/TACIT.md",
                "{}",
                refused.content
            );
            assert!(write(&home, trust, &nested).is_error, "{nested}");
        }
    }
    // These don't exist yet, and a disk that ignores case would take either spelling.
    for path in ["hooks.json", "Hooks.json", "HOO\u{212a}S.JSON"] {
        assert!(write(&bundle, Trust::Own, path).is_error, "{path}");
    }
    assert!(!write(&bundle, Trust::Own, "desk/a.md").is_error);
    assert!(!write(&bundle, Trust::Own, "state/tmp/a.txt").is_error);
    assert!(!write(&bundle, Trust::Own, "new/a.md").is_error);
    for path in ["desk/a.md", "new/a.md", "a.txt", "state/tmp/a.txt"] {
        assert!(write(&bundle, Trust::Friend, path).is_error, "{path}");
    }
    // A workspace inside the bundle is as private as the folder it is.
    for (trust, listed) in [(Trust::Friend, false), (Trust::Own, true)] {
        let fs = FsTools::new(place(&bundle.join("desk")));
        for (tool, pattern) in [("glob", "**"), ("grep", "x")] {
            let said = run(&fs, trust, tool, json!({"pattern": pattern})).content;
            assert_eq!(said.contains("a.md"), listed, "{tool}: {said}");
        }
    }
    // An editor's repository has folders by these names too, and they are only folders.
    assert!(!write(&repo, Trust::Friend, "tools/a.sh").is_error);
    assert!(!write(&bundle, Trust::Family, "habits/x.md").is_error);
    assert!(!write(&bundle, Trust::Family, "psyche/SOUL.md").is_error);
}
