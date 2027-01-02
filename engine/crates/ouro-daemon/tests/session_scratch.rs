//! Synthetic sessions use the real shell and a local stand-in publisher, never GitHub.

use crate::patience::until_some;
use ouro_core::{CancelToken, ModelError, ModelExecutor, ModelRequest, ModelStream, Trust};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use serde_json::{Value, json};
use std::path::Path;

struct SeesScratchGuidance;

impl ModelExecutor for SeesScratchGuidance {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        assert!(request.system.iter().any(|block| {
            block
                .text
                .contains("A folder that was already there is not yours to remove")
        }));
        let shell = request
            .tools
            .iter()
            .find(|tool| tool.name == "shell")
            .unwrap();
        assert!(
            shell
                .description
                .contains("this session's persistent scratch")
        );
        assert!(
            shell
                .description
                .contains(if cfg!(windows) { "%TMPDIR%" } else { "$TMPDIR" })
        );
        SyntheticModel.complete(request, cancel)
    }
}

fn run(daemon: &Daemon, root: &Path, session: &str, tool: &str, mut input: Value) -> Value {
    if tool == "shell" {
        input["cwd"] = json!(root);
    }
    let mut turn = TurnRequest::new(session, &format!("/tool {tool} {input}"));
    turn.trust = Trust::Family;
    daemon.run_turn(&turn, &SeesScratchGuidance).unwrap();
    let history: Vec<Value> = serde_json::from_str(
        &std::fs::read_to_string(
            root.join("state/sessions")
                .join(format!("{session}.history.json")),
        )
        .unwrap(),
    )
    .unwrap();
    let block = history
        .iter()
        .rev()
        .flat_map(|message| message["content"].as_array().unwrap().iter().rev())
        .find(|block| block["type"] == "tool_result")
        .unwrap();
    assert_ne!(block["is_error"], true, "{block}");
    serde_json::from_str(block["content"].as_str().unwrap()).unwrap()
}

fn shell(daemon: &Daemon, root: &Path, session: &str, command: &str) -> Value {
    run(daemon, root, session, "shell", json!({"command": command}))
}

#[test]
fn two_sessions_publish_their_own_scratch_after_background_work_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("owner.ouro");
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    for folder in ["psyche", "habits", "desk", "site", "skills", "state/test"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "owner", "outward": lane, "inner": lane,
            "senses": {"cli": {"enabled": true}}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
    let existing = root.join("state/test/pr.md");
    let finished = b"Previously finished work; not this session's scratch.\n";
    std::fs::write(&existing, finished).unwrap();
    std::fs::create_dir_all(root.join("state/tmp")).unwrap();
    let legacy = root.join("state/tmp/pr.md");
    std::fs::write(&legacy, b"Legacy shared scratch; leave it alone.\n").unwrap();
    let before = std::fs::metadata(&existing).unwrap().modified().unwrap();
    let folder_before = std::fs::metadata(existing.parent().unwrap()).unwrap();
    std::fs::write(root.join("publish.sh"), "cat \"$1\"\n").unwrap();
    std::fs::write(root.join("publish.cmd"), "@type \"%~1\"\r\n").unwrap();
    let publish = if cfg!(windows) {
        format!(
            "call \"{}\" \"%TMPDIR%\\pr.md\"",
            root.join("publish.cmd").display()
        )
    } else {
        format!(
            "sh \"{}\" \"$TMPDIR/pr.md\"",
            root.join("publish.sh").display()
        )
    };
    let show_temp = if cfg!(windows) {
        "echo %TMPDIR%"
    } else {
        "printf '%s' \"$TMPDIR\""
    };
    let sessions = [
        ("fictional-first", "First description"),
        ("fictional-second", "Second description"),
    ];
    let daemon = Daemon::open(&root).unwrap();
    let paths: Vec<_> = sessions
        .iter()
        .map(|(session, _)| {
            let result = shell(&daemon, &root, session, show_temp);
            let path = result["stdout"].as_str().unwrap().trim().to_owned();
            assert!(!Path::new(&path).starts_with(root.join("state/test")));
            path
        })
        .collect();
    assert_ne!(paths[0], paths[1]);
    for path in &paths {
        assert_eq!(Path::new(path).file_name().unwrap().len(), 24);
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = sessions
            .iter()
            .map(|(session, text)| {
                let daemon = &daemon;
                let root = &root;
                scope.spawn(move || {
                    let command = if cfg!(windows) {
                        format!("echo {text}> \"%TMPDIR%\\pr.md\"")
                    } else {
                        format!("printf '{text}\\n' > \"$TMPDIR/pr.md\"")
                    };
                    shell(daemon, root, session, &command);
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    });
    let mut jobs = Vec::new();
    for (session, text) in sessions {
        let published = shell(&daemon, &root, session, &publish);
        assert_eq!(published["stdout"].as_str().unwrap().trim_end(), text);
        let job = run(
            &daemon,
            &root,
            session,
            "shell",
            json!({"command": publish, "background": true}),
        );
        jobs.push((session, text, job["job_id"].as_str().unwrap().to_owned()));
    }
    drop(daemon);
    let restarted = Daemon::open(&root).unwrap();
    for ((session, text, job), original_path) in jobs.iter().zip(&paths) {
        let result = until_some("background stand-in publisher to exit", || {
            let result = run(
                &restarted,
                &root,
                session,
                "job_status",
                json!({"job_id": job}),
            );
            (result["status"] == "exited").then_some(result)
        });
        assert_eq!(result["exit_code"], 0, "{result}");
        assert_eq!(
            result["log_tail"].as_str().unwrap().trim_end(),
            *text,
            "{result}"
        );
        let reopened_path = shell(&restarted, &root, session, show_temp);
        assert_eq!(
            reopened_path["stdout"].as_str().unwrap().trim(),
            original_path
        );
        let published = shell(&restarted, &root, session, &publish);
        assert_eq!(published["stdout"].as_str().unwrap().trim_end(), *text);
        println!(
            "{session}: distinct 24-character scratch; foreground, background and reopened publisher kept {text:?}"
        );
    }
    assert_eq!(std::fs::read(&existing).unwrap(), finished);
    assert_eq!(
        std::fs::read(&legacy).unwrap(),
        b"Legacy shared scratch; leave it alone.\n"
    );
    assert_eq!(
        std::fs::metadata(&existing).unwrap().modified().unwrap(),
        before
    );
    let folder_after = std::fs::metadata(existing.parent().unwrap()).unwrap();
    assert_eq!(
        folder_before.modified().unwrap(),
        folder_after.modified().unwrap()
    );
    assert_eq!(folder_before.created().ok(), folder_after.created().ok());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            (folder_before.dev(), folder_before.ino()),
            (folder_after.dev(), folder_after.ino())
        );
    }
    assert_eq!(
        std::fs::read_dir(existing.parent().unwrap())
            .unwrap()
            .count(),
        1
    );
    println!(
        "Pre-existing shared state/test/pr.md and its bytes are unchanged; no cleanup command ran."
    );
}
