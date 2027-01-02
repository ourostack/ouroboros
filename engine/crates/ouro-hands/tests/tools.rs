use crate::patience::eventually as wait_for;
use ouro_arc::{ArcStore, JobStatus, NewJob};
use ouro_core::exec::*;
use ouro_core::hooks::Hooks;
use ouro_core::message::*;
use ouro_core::policy::PolicyEngine;
use ouro_core::redact::SecretRedactor;
use ouro_core::subagent::*;
use ouro_core::telemetry::NullSink;
use ouro_core::turn::TurnConfig;
use ouro_hands::*;
use ouro_sandbox::{NetworkScope, Sandbox, SandboxSpec};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

fn ctx() -> ToolContext {
    ToolContext {
        bundle_id: "b".into(),
        session_id: "s".into(),
        trust: Trust::Own,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    }
}

fn run(tools: &dyn ToolExecutor, name: &str, input: Value) -> ToolOutcome {
    tools.execute(
        &ToolCall {
            id: "c".into(),
            name: name.into(),
            input,
        },
        &ctx(),
    )
}

#[test]
fn fs_tools_read_write_edit_glob_grep() {
    let dir = tempfile::tempdir().unwrap();
    let fs = FsTools::new(dir.path());
    assert!(
        !run(
            &fs,
            "write_file",
            json!({"path": "src/a.txt", "content": "one\ntwo\nthree\n"})
        )
        .is_error
    );
    let read = run(
        &fs,
        "read_file",
        json!({"path": "src/a.txt", "offset": 2, "limit": 1}),
    );
    assert!(
        read.content.contains("two") && !read.content.contains("one"),
        "{}",
        read.content
    );
    assert!(
        !run(
            &fs,
            "edit_file",
            json!({"path": "src/a.txt", "old": "two", "new": "2"})
        )
        .is_error
    );
    assert!(
        std::fs::read_to_string(dir.path().join("src/a.txt"))
            .unwrap()
            .contains("\n2\n")
    );
    let missing = run(
        &fs,
        "edit_file",
        json!({"path": "src/a.txt", "old": "zzz", "new": "y"}),
    );
    assert!(missing.is_error);
    run(
        &fs,
        "write_file",
        json!({"path": "src/b.txt", "content": "x\nx\n"}),
    );
    let ambiguous = run(
        &fs,
        "edit_file",
        json!({"path": "src/b.txt", "old": "x", "new": "y"}),
    );
    assert!(ambiguous.is_error && ambiguous.content.contains("2 places"));
    assert!(
        !run(
            &fs,
            "edit_file",
            json!({"path": "src/b.txt", "old": "x", "new": "y", "replace_all": true})
        )
        .is_error
    );
    let glob = run(&fs, "glob", json!({"pattern": "**/*.txt"}));
    assert!(glob.content.contains("src/a.txt") && glob.content.contains("src/b.txt"));
    assert_eq!(
        run(&fs, "glob", json!({"pattern": "*.txt"})).content,
        "no matches"
    );
    let grep = run(
        &fs,
        "grep",
        json!({"pattern": "thr+ee", "glob": "src/*.txt"}),
    );
    assert_eq!(grep.content, "src/a.txt:3:three");
}

#[test]
fn fs_tools_refuse_paths_outside_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("s.txt"), "secret").unwrap();
    let fs = FsTools::new(dir.path());
    for path in [
        "../x.txt".to_string(),
        outside.path().join("s.txt").to_string_lossy().into_owned(),
    ] {
        let r = run(&fs, "read_file", json!({"path": path}));
        assert!(r.is_error, "{path}: {}", r.content);
        assert!(run(&fs, "write_file", json!({"path": path, "content": "x"})).is_error);
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let r = run(&fs, "read_file", json!({"path": "link/s.txt"}));
        assert!(r.is_error && r.content.contains("outside"), "{}", r.content);

        // Dangling symlink pointing outside the workspace must NOT allow writing outside!
        let outside_new = outside.path().join("escaped.txt");
        std::os::unix::fs::symlink(&outside_new, dir.path().join("dangling.txt")).unwrap();
        let w = run(
            &fs,
            "write_file",
            json!({"path": "dangling.txt", "content": "pwned"}),
        );
        assert!(w.is_error, "dangling symlink write must be rejected: {w:?}");
        assert!(
            !outside_new.exists(),
            "dangling symlink must never create file outside workspace"
        );
    }
}

/// A folder of the workspace takes turns with a link to a folder elsewhere while the tools run.
#[cfg(unix)]
#[test]
fn file_tools_stay_in_the_workspace_while_its_folders_change() {
    use base64::Engine as _;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    let base = tempfile::tempdir().unwrap();
    let base = base.path().canonicalize().unwrap();
    let (open, other) = (base.join("open"), base.join("other"));
    let dir = open.join("dir");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir(&other).unwrap();
    let gif = |color| {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(1, 1, image::Rgb(color))
            .write_to(&mut bytes, image::ImageFormat::Gif)
            .unwrap();
        bytes.into_inner()
    };
    let own_gif = gif([255, 0, 0]);
    let other_gif = gif([0, 0, 255]);
    let own_image = format!(
        "data:image/gif;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&own_gif)
    );
    let other_image = format!(
        "data:image/gif;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&other_gif)
    );
    std::fs::write(dir.join("a.txt"), "mine\n").unwrap();
    std::fs::write(dir.join("a.gif"), own_gif).unwrap();
    std::fs::write(other.join("a.txt"), "not yours\n").unwrap();
    std::fs::write(other.join("a.gif"), other_gif).unwrap();
    std::fs::write(other.join("theirs.txt"), "not yours\n").unwrap();
    let before = std::fs::read_dir(&other).unwrap().count();

    let files = FsTools::new(open.as_path());
    let patches = PatchTools::new(open.as_path());
    let images = VisionTools::new(open.as_path());
    let patch = |body: &str| json!({"patch": format!("*** Begin Patch\n{body}\n*** End Patch")});
    let calls: Vec<(&dyn ToolExecutor, &str, Value)> = vec![
        (&files, "read_file", json!({"path": "dir/a.txt"})),
        (
            &files,
            "grep",
            json!({"pattern": "yours|mine", "path": "."}),
        ),
        (
            &files,
            "grep",
            json!({"pattern": "yours|mine", "path": "dir/a.txt"}),
        ),
        (&files, "glob", json!({"pattern": "**/*"})),
        (
            &files,
            "write_file",
            json!({"path": "dir/a.txt", "content": "mine\n"}),
        ),
        (
            &files,
            "write_file",
            json!({"path": "dir/new/b.txt", "content": "x"}),
        ),
        (
            &files,
            "append_file",
            json!({"path": "dir/a.txt", "content": "mine\n"}),
        ),
        (
            &files,
            "edit_file",
            json!({"path": "dir/a.txt", "old": "yours", "new": "changed"}),
        ),
        (
            &patches,
            "apply_patch",
            patch("*** Add File: dir/c.txt\n+x"),
        ),
        (
            &patches,
            "apply_patch",
            patch("*** Delete File: dir/theirs.txt"),
        ),
        (&images, "view_image", json!({"path": "dir/a.gif"})),
    ];
    let own = ToolContext {
        trust: Trust::Own,
        ..ctx()
    };
    let make = |name: &str, input: &Value| ToolCall {
        id: "c1".into(),
        name: name.into(),
        input: input.clone(),
    };
    // While nothing changes, every call reaches the files. Two look for what only the other folder has.
    for (tool, name, input) in &calls {
        let said = tool.execute(&make(name, input), &own);
        let (fails, says) = match *name {
            "edit_file" => (true, "was not found in"),
            "apply_patch" if input.to_string().contains("Delete File") => (true, "does not exist"),
            "read_file" | "grep" => (false, "mine"),
            "glob" => (false, "dir/a.txt"),
            _ => (false, ""),
        };
        let as_expected = said.is_error == fails && said.content.contains(says);
        assert!(as_expected, "{name} {input}: {}", said.content);
        if *name == "view_image" {
            let [ContentBlock::Media { handle, .. }] = said.media.as_slice() else {
                panic!("view_image did not attach one picture: {said:?}");
            };
            assert_eq!(handle, &own_image);
            assert_ne!(handle, &other_image);
        }
    }
    std::fs::remove_file(dir.join("c.txt")).unwrap();
    std::fs::remove_dir_all(dir.join("new")).unwrap();

    let done = AtomicBool::new(false);
    let mut wrong: Vec<String> = Vec::new();
    // Stops the other thread even when this one fails.
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Relaxed);
        }
    }
    std::thread::scope(|threads| {
        let _stop = Stop(&done);
        threads.spawn(|| {
            let aside = open.join("aside");
            while !done.load(Relaxed) {
                // On a Mac, a tool that looked `dir` up as it moved has it by this name, and can make it again.
                while std::fs::rename(&dir, &aside).is_err() {
                    assert!(dir.is_dir());
                    let _ = std::fs::remove_dir_all(&aside);
                }
                let _ = std::os::unix::fs::symlink(&other, &dir);
                std::thread::yield_now();
                // The link, or a folder a tool made while there was nothing here.
                while std::fs::rename(&aside, &dir).is_err() {
                    let _ = std::fs::remove_file(&dir);
                    let _ = std::fs::remove_dir_all(&dir);
                }
                // So that adding it is a new file each time.
                let _ = std::fs::remove_file(dir.join("c.txt"));
                std::thread::yield_now();
            }
        });
        for (tool, name, input) in calls {
            let call = make(name, &input);
            let until = std::time::Instant::now() + std::time::Duration::from_millis(700);
            while std::time::Instant::now() < until {
                let said = tool.execute(&call, &own);
                let image = said.media.iter().any(
                    |m| matches!(m, ContentBlock::Media { handle, .. } if handle == &other_image),
                );
                let intact = std::fs::read(other.join("a.txt")).is_ok_and(|t| t == b"not yours\n")
                    && std::fs::read_dir(&other).unwrap().count() == before;
                let listed = said.content.contains("theirs.txt") && name == "glob";
                if image || !intact || listed || said.content.contains("not yours") {
                    wrong.push(format!("{} {}: {}", name, call.input, said.content));
                    let _ = std::fs::remove_dir_all(other.join("new"));
                    let _ = std::fs::remove_file(other.join("c.txt"));
                    std::fs::write(other.join("a.txt"), "not yours\n").unwrap();
                    std::fs::write(other.join("theirs.txt"), "not yours\n").unwrap();
                    break;
                }
            }
        }
    });
    assert!(wrong.is_empty(), "{}", wrong.join("\n---\n"));
}

fn manager(dir: &Path, sandbox: Arc<Sandbox>) -> Arc<JobManager> {
    let store = Arc::new(ArcStore::open(&dir.join("state/ouro.db")).unwrap());
    Arc::new(JobManager::new(store, sandbox, dir.join("jobs")))
}

fn spec() -> SandboxSpec {
    SandboxSpec::locked_down("workspace").network(NetworkScope::Deny)
}

#[cfg(windows)]
#[test]
#[ignore = "changes a disposable AppContainer profile on the Windows CI runner"]
fn windows_shell_friend() {
    use ouro_sandbox::{install_windows_shell, uninstall_windows_shell, windows_shell_status};
    use std::net::TcpListener;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("test copy.ouro");
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(root.join("agent.json"), "{}").unwrap();
    std::fs::write(root.join("state/private"), "daemon-only").unwrap();
    std::fs::write(dir.path().join("outside"), "outside-only").unwrap();
    let sandbox = Arc::new(Sandbox::for_bundle(&root));
    let shell = ShellTools::new(
        root.clone(),
        spec(),
        sandbox.clone(),
        manager(&root, sandbox),
    );
    let friend = |command: &str, background: bool| {
        shell.execute(
            &ToolCall {
                id: "c".into(),
                name: "shell".into(),
                input: json!({"command":command, "background":background}),
            },
            &ToolContext {
                trust: Trust::Friend,
                ..ctx()
            },
        )
    };
    let refused = || {
        let out = friend("echo unconfined", false);
        assert!(
            out.is_error && out.content.contains("sandbox_unavailable"),
            "{out:?}"
        );
    };
    let detached_refused = || {
        let cancel = CancelToken::new();
        cancel.cancel();
        for input in [
            json!({"command":"echo job", "background":true}),
            json!({"command":"echo watch", "wake_on":"exit"}),
        ] {
            let out = shell.execute_cancellable(
                &ToolCall {
                    id: "c".into(),
                    name: "shell".into(),
                    input,
                },
                &ToolContext {
                    trust: Trust::Friend,
                    ..ctx()
                },
                &cancel,
            );
            assert!(
                out.is_error && out.content.contains("foreground"),
                "{out:?}"
            );
            assert!(!root.join("jobs").exists());
        }
    };
    detached_refused();
    refused();
    install_windows_shell(&root).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        install_windows_shell(&root).unwrap();
        let status = windows_shell_status(&root).unwrap();
        assert!(status.profile && status.entry, "{status:?}");
        detached_refused();
        let run = |command: &str| {
            let out = friend(command, false);
            let body: Value = serde_json::from_str(&out.content)
                .unwrap_or_else(|_| panic!("{command}: {}", out.content));
            assert!(
                body["sandbox"].as_str().unwrap().starts_with("windows:"),
                "{body}"
            );
            body
        };
        let cwd = run("cd");
        assert_eq!(cwd["exit_code"], 0, "{cwd}");
        assert_eq!(
            Path::new(cwd["stdout"].as_str().unwrap().trim()),
            ouro_sandbox::canonical(&root).unwrap()
        );
        let turn = run("echo %OURO_TURN%");
        let given: Value = serde_json::from_str(turn["stdout"].as_str().unwrap().trim()).unwrap();
        assert_eq!(given["trust"], "friend");
        assert!(given["until"].as_u64().unwrap() > SystemClock.now_ms());
        let ok = run("echo confined");
        assert_eq!(ok["exit_code"], 0, "{ok}");
        assert!(ok["stdout"].as_str().unwrap().contains("confined"), "{ok}");
        let quoted = run(r#"echo "two words""#);
        assert_eq!(quoted["exit_code"], 0, "{quoted}");
        assert_eq!(quoted["stdout"].as_str().unwrap().trim(), r#""two words""#);
        let hostname = run("hostname");
        assert_eq!(hostname["exit_code"], 0, "{hostname}");
        assert!(!hostname["stdout"].as_str().unwrap().trim().is_empty());
        for (file, contents) in [
            (r"..\outside", "outside-only"),
            (r"state\private", "daemon-only"),
            ("agent.json", "{}"),
        ] {
            let absolute = ouro_sandbox::canonical(&root.join(file)).unwrap();
            for path in [Path::new(file), &absolute] {
                let read = run(&format!("type \"{}\"", path.display()));
                assert_eq!(read["exit_code"], 1, "{read}");
                assert!(
                    !read["stdout"].as_str().unwrap().contains(contents),
                    "{read}"
                );
                let write = run(&format!("echo changed>\"{}\"", path.display()));
                assert_eq!(write["exit_code"], 1, "{write}");
                assert_eq!(std::fs::read_to_string(&absolute).unwrap(), contents);
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let network = run(&format!("curl.exe -q --max-time 3 http://{address}/"));
        assert_eq!(network["exit_code"], 7, "{network}");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let background = friend("echo changed>state\\private", true);
        assert!(background.is_error && background.content.contains("sandbox unavailable"));
        assert!(!root.join("jobs").exists());
    }));
    uninstall_windows_shell(&root).unwrap();
    let status = windows_shell_status(&root).unwrap();
    assert!(!status.entry && !status.profile, "{status:?}");
    refused();
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

fn can_sandbox(work: &Path) -> bool {
    Sandbox::detect()
        .select(&spec().reads(work).writes(work))
        .is_ok()
}

#[test]
fn shell_runs_in_the_sandbox_or_refuses_typed() {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    let shell = ShellTools::new(
        work.path(),
        spec(),
        sandbox,
        manager(state.path(), Arc::new(Sandbox::detect())),
    );
    let out = run(&shell, "shell", json!({"command": "echo hello"}));
    if can_sandbox(work.path()) {
        assert!(!out.is_error, "{}", out.content);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["exit_code"], 0);
        assert!(v["stdout"].as_str().unwrap().contains("hello"));
        let leak = run(
            &shell,
            "shell",
            json!({"command": "echo x > /tmp/ouro-shell-leak-test"}),
        );
        // A refused write fails the command, so the result is an error with its full body.
        assert!(leak.is_error, "{}", leak.content);
        let v: Value = serde_json::from_str(&leak.content).unwrap();
        assert_ne!(v["exit_code"], 0);
    } else {
        assert!(
            out.is_error && out.content.contains("sandbox_unavailable"),
            "{}",
            out.content
        );
    }
    assert!(run(&shell, "shell", json!({"command": "ls", "cwd": "../.."})).is_error);
}

#[test]
fn the_shell_starts_nothing_that_would_show_a_vault_value() {
    let state = tempfile::tempdir().unwrap();
    let bundle = state.path().join("fixture.ouro");
    std::fs::create_dir(&bundle).unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    let jobs = manager(state.path(), sandbox.clone());
    let shell = ShellTools::new(bundle.as_path(), spec(), sandbox, jobs);
    let get = "touch ran; ouro vault item get --agent fixture --item examples/sample";
    for input in [
        json!({"command": get}),
        json!({"command": get, "background": true}),
        json!({"command": get, "wake_on": "exit", "prompt": "look"}),
    ] {
        let ctx = ToolContext {
            trust: Trust::Family,
            ..ctx()
        };
        let call = ToolCall {
            id: "c".into(),
            name: "shell".into(),
            input,
        };
        let out = shell.execute(&call, &ctx);
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("nothing ran"), "{}", out.content);
    }
    assert!(!bundle.join("ran").exists());
}

#[test]
fn shell_session_id_identifies_the_caller_even_with_a_stale_parent() {
    const STALE: &str = "stale-parent-id";
    if std::env::var("OURO_SESSION_ID").as_deref() != Ok(STALE) {
        // Give only this test process a stale value, never the parallel test runner.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tools::shell_session_id_identifies_the_caller_even_with_a_stale_parent",
            ])
            .env("OURO_SESSION_ID", STALE)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    let jobs = manager(state.path(), sandbox.clone());
    let shell = ShellTools::new(work.path(), spec(), sandbox, jobs.clone());
    let command = if cfg!(windows) {
        "echo %OURO_SESSION_ID%"
    } else {
        r#"echo "$OURO_SESSION_ID""#
    };
    let run = |caller: &ToolContext, background: bool| {
        let call = ToolCall {
            id: "call".into(),
            name: "shell".into(),
            input: json!({"command": command, "background": background}),
        };
        let out = shell.execute(&call, caller);
        assert!(!out.is_error, "{}", out.content);
        let body: Value = serde_json::from_str(&out.content).unwrap();
        if background {
            let id = body["job_id"].as_str().unwrap();
            let job = || jobs.store().get_job(id).unwrap().unwrap();
            assert!(wait_for(|| job().status == JobStatus::Exited));
            assert_eq!(job().command, command);
            jobs.log_tail(&job(), 4000).trim().to_string()
        } else {
            body["stdout"].as_str().unwrap().trim().to_string()
        }
    };
    let caller = ToolContext {
        trust: Trust::Family,
        session_id: "chat:+15550100100/user@example.invalid".into(),
        ..ctx()
    };
    let first = run(&caller, false);
    assert_eq!(first.len(), 64);
    assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(!first.contains("15550100100"));
    assert_eq!(run(&caller, true), first);
    if can_sandbox(work.path()) {
        let mut friend = caller.clone();
        friend.trust = Trust::Friend;
        assert_eq!(run(&friend, false), first);
        assert_eq!(run(&friend, true), first);
    }
    let mut child = caller.clone();
    child.session_id.push_str("/child");
    assert_ne!(run(&child, false), first);
    let mut peer = caller.clone();
    peer.session_id = "chat:+15550100100/other@example.invalid".into();
    assert_ne!(run(&peer, true), first);
    assert_eq!(run(&caller, false), first);
    let mut renamed = caller;
    renamed.bundle_id = "renamed-agent".into();
    assert_eq!(run(&renamed, false), first);
    assert_eq!(std::env::var("OURO_SESSION_ID").unwrap(), STALE);
}

#[test]
fn a_shell_passes_on_its_turns_trust_until_its_time_limit() {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    let jobs = manager(state.path(), sandbox.clone());
    let shell = ShellTools::new(work.path(), spec(), sandbox, jobs.clone());
    let command = if cfg!(windows) {
        "echo %OURO_TURN%"
    } else {
        r#"echo "$OURO_TURN""#
    };
    let turn = |trust: Trust, background: bool| -> Value {
        let call = ToolCall {
            id: "call".into(),
            name: "shell".into(),
            input: json!({"command": command, "background": background}),
        };
        let out = shell.execute(&call, &ToolContext { trust, ..ctx() });
        assert!(!out.is_error, "{}", out.content);
        let body: Value = serde_json::from_str(&out.content).unwrap();
        let printed = if background {
            let id = body["job_id"].as_str().unwrap();
            let job = || jobs.store().get_job(id).unwrap().unwrap();
            assert!(wait_for(|| job().status == JobStatus::Exited));
            jobs.log_tail(&job(), 4000)
        } else {
            body["stdout"].as_str().unwrap().to_string()
        };
        serde_json::from_str(printed.trim()).unwrap()
    };
    let mut levels = vec![Trust::Family];
    if can_sandbox(work.path()) {
        levels.push(Trust::Friend);
    }
    for trust in levels {
        let given = turn(trust, false);
        assert_eq!(given["trust"], trust.as_str());
        assert!(given["until"].as_u64().unwrap() > SystemClock.now_ms());
        // Nothing stops a background job on time, so its details have no end.
        assert_eq!(turn(trust, true), json!({"trust": trust.as_str()}));
    }
    // A coding tool works on after the command that started it.
    let cancel = CancelToken::new();
    let ran = jobs.run_as_owner(command, work.path(), "s", vec![], &cancel);
    let given: Value = serde_json::from_str(ran.unwrap().stdout.trim()).unwrap();
    assert_eq!(given, json!({"trust": "family"}));
}

#[cfg(windows)]
#[test]
fn windows_shell_preserves_quoted_source_in_background_and_foreground() {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    let jobs = manager(state.path(), sandbox.clone());
    let shell = ShellTools::new(work.path(), spec(), sandbox, jobs.clone());
    std::fs::write(
        work.path().join("program.py"),
        "import time; print(5355, flush=True); time.sleep(0.1)\n",
    )
    .unwrap();
    std::fs::write(work.path().join("quoted program.py"), "print(5355)\n").unwrap();
    let bin = work.path().join("program files");
    std::fs::create_dir(&bin).unwrap();
    let cmd = bin.join("cmd.exe");
    std::fs::copy(
        Path::new(&std::env::var("SystemRoot").unwrap()).join("System32/cmd.exe"),
        &cmd,
    )
    .unwrap();
    let executable = format!("\"{}\" /D /C echo 5355", cmd.display());
    for (command, expected, code) in [
        (
            r#"python -c "import time; print(5355, flush=True); time.sleep(0.1)""#,
            "5355",
            0,
        ),
        ("python program.py", "5355", 0),
        (r#"python "quoted program.py""#, "5355", 0),
        (executable.as_str(), "5355", 0),
        (
            r#"python -c "import sys; print(5355); print('stderr', file=sys.stderr); sys.exit(7)""#,
            "5355",
            7,
        ),
        (
            r#"echo one> "a file.txt" & type "a file.txt" | findstr one"#,
            "one",
            0,
        ),
    ] {
        for background in [true, false] {
            let out = shell.execute(
                &ToolCall {
                    id: "c".into(),
                    name: "shell".into(),
                    input: json!({"command": command, "background": background}),
                },
                &ToolContext {
                    trust: Trust::Family,
                    ..ctx()
                },
            );
            let body: Value = serde_json::from_str(&out.content).unwrap();
            if background {
                assert!(!out.is_error, "{body}");
                let id = body["job_id"].as_str().unwrap();
                let job = || jobs.store().get_job(id).unwrap().unwrap();
                assert!(wait_for(|| job().status == JobStatus::Exited), "{body}");
                let job = job();
                assert_eq!(job.exit_code, Some(code), "{command}: {job:?}");
                assert_eq!(job.command, command);
                let saved = std::fs::read_to_string(&job.log_path).unwrap();
                let tail = jobs.log_tail(&job, 4000);
                assert_eq!(saved, tail);
                assert!(saved.lines().any(|line| line.trim() == expected), "{saved}");
                assert_eq!(saved.contains("stderr"), code == 7, "{saved}");
            } else {
                assert_eq!(out.is_error, code != 0, "{body}");
                assert_eq!(body["exit_code"], code, "{command}: {body}");
                assert_eq!(body["stdout"].as_str().unwrap().trim(), expected, "{body}");
                assert_eq!(
                    body["stderr"].as_str().unwrap().trim(),
                    if code == 7 { "stderr" } else { "" },
                    "{body}"
                );
            }
        }
    }
}

#[cfg(windows)]
#[test]
fn windows_generic_arguments_are_not_reinterpreted_as_shell_source() {
    use ouro_sandbox::CommandSpec;

    let work = tempfile::tempdir().unwrap();
    let sandbox = Sandbox::detect();
    let spec = SandboxSpec::unsandboxed("owner");
    for args in [
        vec!["/C", r#"python -c print("kept")"#],
        vec!["/S", "/C", r#"python -c print("kept")"#],
    ] {
        let command = CommandSpec::new("cmd", &args, work.path());
        let out = sandbox
            .run(&spec, &command, &CancelToken::new(), None)
            .unwrap();
        assert_eq!(out.exit_code, Some(0), "{args:?}: {out:?}");
        assert_eq!(out.stdout.trim(), "kept", "{args:?}: {out:?}");
        let log = work.path().join("log");
        std::fs::write(&log, "").unwrap();
        let mut detached = sandbox.spawn_detached(&spec, &command, &log).unwrap();
        assert!(detached.child.wait().unwrap().success(), "{args:?}");
        assert_eq!(std::fs::read_to_string(&log).unwrap().trim(), "kept");
    }

    let arguments = ["two words", "", r"trail\", r#"a"b"#, "&|<>^()%!"];
    let mut args = vec!["-c", "import json,sys; print(json.dumps(sys.argv[1:]))"];
    args.extend(arguments);
    let command = CommandSpec::new("python", &args, work.path());
    let out = sandbox
        .run(&spec, &command, &CancelToken::new(), None)
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{out:?}");
    assert_eq!(
        serde_json::from_str::<Value>(out.stdout.trim()).unwrap(),
        json!(arguments)
    );
    let log = work.path().join("argv.log");
    let mut detached = sandbox.spawn_detached(&spec, &command, &log).unwrap();
    assert!(detached.child.wait().unwrap().success());
    let saved = std::fs::read_to_string(log).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(saved.trim()).unwrap(),
        json!(arguments)
    );
}

#[cfg(unix)]
#[test]
fn shell_commands_get_normal_modes_but_state_stays_private() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    // Give only this copy of the test a private mask, home and temporary folder.
    let Some(root) = std::env::var_os("OURO_TEST_PRIVATE_PARENT") else {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let dir = root.path().canonicalize().unwrap();
        let output = std::process::Command::new("/bin/sh")
            .env_clear()
            .env("OURO_TEST_PRIVATE_PARENT", &dir)
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&dir)
            .args(["-c", r#"umask 077 && exec "$1" --exact "$2""#, "ouro-test"])
            .arg(std::env::current_exe().unwrap())
            .arg("tools::shell_commands_get_normal_modes_but_state_stays_private")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        root.close().unwrap();
        return;
    };
    let root = Path::new(&root);
    assert_eq!(std::env::current_dir().unwrap(), root);
    assert_eq!(std::env::temp_dir(), root);
    assert_eq!(std::env::home_dir().unwrap(), root);
    assert_eq!(mode(root), 0o700);

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }
    fn private_write(dir: &Path) {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("file"), b"state").unwrap();
        assert_eq!(mode(dir), 0o700);
        assert_eq!(mode(&dir.join("file")), 0o600);
    }

    let state = tempfile::tempdir().unwrap();
    private_write(&state.path().join("before"));
    let sandbox = Arc::new(Sandbox::with_capabilities(ouro_sandbox::Capabilities {
        os: ouro_sandbox::HostOs::current(),
        native: None,
        containers: vec![],
    }));
    let jobs = manager(state.path(), sandbox.clone());
    let owner = ToolContext {
        trust: Trust::Family,
        ..ctx()
    };
    let mut seen = Vec::new();
    for (name, mut input) in [
        ("foreground", json!({})),
        ("background", json!({"background": true})),
        ("watch-exit", json!({"wake_on": "exit"})),
        ("watch-line", json!({"wake_on": "line", "match": "^u="})),
    ] {
        let work = tempfile::tempdir().unwrap();
        let shell = ShellTools::new(work.path(), spec(), sandbox.clone(), jobs.clone());
        let checkout = work.path().join("checkout");
        let command = r#"set -e
test "$0" = /bin/bash
out='C:\data\cache running'
test "$(echo "$out" | grep -c running)" -eq 1
test "$#" -eq 0
umask -S
mkdir checkout
printf '%s' 'literal "$1"' > checkout/file
(umask 077; : > checkout/private)
"#;
        let foreground = name == "foreground";
        let finish = if foreground {
            // Bound the child even if its parent disappears: wait_for's 20 s in 50 ms steps.
            r#"left=400
until test -f during/file; do
    test "$left" -gt 0 || exit 1
    left=$((left - 1))
    sleep 0.05
done"#
        } else {
            "exit 7"
        };
        input["command"] = json!(format!("{command}{finish}"));
        let call = ToolCall {
            id: name.into(),
            name: "shell".into(),
            input,
        };
        let out = std::thread::scope(|scope| {
            if foreground {
                scope.spawn(|| {
                    assert!(wait_for(|| checkout.join("file").exists()));
                    private_write(&work.path().join("during"));
                });
            }
            shell.execute(&call, &owner)
        });
        assert!(!out.is_error, "{name}: {}", out.content);
        let body: Value = serde_json::from_str(&out.content).unwrap();
        let mask = if foreground {
            assert_eq!(body["exit_code"], 0);
            body["stdout"].as_str().unwrap().to_owned()
        } else {
            let id = body["job_id"].as_str().unwrap();
            let job = || jobs.store().get_job(id).unwrap().unwrap();
            assert!(wait_for(|| job().status == JobStatus::Exited));
            let job = job();
            assert_eq!(job.exit_code, Some(7));
            assert_eq!(call.input["command"], job.command);
            if let Some(wake) = call.input.get("wake_on") {
                let watch = body["watch_id"].as_str().unwrap();
                let record = jobs
                    .store()
                    .get_record(ouro_arc::KIND_JOB_MONITORS, watch)
                    .unwrap()
                    .unwrap();
                assert_eq!(record.body["job_id"], id);
                assert_eq!(&record.body["wake_on"], wake);
                assert_eq!(record.body["command"], job.command);
            }
            let log = Path::new(&job.log_path);
            let dir = log.parent().unwrap();
            assert_eq!(mode(dir), 0o700);
            assert_eq!(mode(log), 0o600);
            assert_eq!(mode(&dir.join("exit")), 0o600);
            assert_eq!(fs::read_to_string(dir.join("exit")).unwrap(), "7");
            fs::read_to_string(log).unwrap()
        };
        assert_eq!(
            fs::read_to_string(checkout.join("file")).unwrap(),
            r#"literal "$1""#
        );
        assert_eq!(mode(&checkout.join("private")), 0o600);
        seen.push(format!(
            "{name}: {} {:03o} {:03o}",
            mask.trim(),
            mode(&checkout.join("file")),
            mode(&checkout),
        ));
        if foreground {
            let denied = run(&shell, "shell", json!({"command": ": > forbidden"}));
            assert!(denied.is_error && denied.content.contains("sandbox_unavailable"));
            assert!(!work.path().join("forbidden").exists());
        }
        private_write(&state.path().join(name));
    }
    private_write(&state.path().join("after"));
    assert_eq!(mode(jobs.store().path()), 0o600);
    assert_eq!(
        seen,
        [
            "foreground: u=rwx,g=rx,o=rx 644 755",
            "background: u=rwx,g=rx,o=rx 644 755",
            "watch-exit: u=rwx,g=rx,o=rx 644 755",
            "watch-line: u=rwx,g=rx,o=rx 644 755",
        ]
    );
}

#[test]
fn background_jobs_survive_a_restart_and_can_be_killed() {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    if !can_sandbox(work.path()) {
        return;
    }
    let sandbox = Arc::new(Sandbox::detect());
    let first = manager(state.path(), sandbox.clone());
    let spec = spec().reads(work.path()).writes(work.path());
    let long = first
        .start(&spec, "echo started; sleep 600", work.path(), &ctx())
        .unwrap();
    let quick = first
        .start(&spec, "echo quick; exit 3", work.path(), &ctx())
        .unwrap();
    assert!(wait_for(
        || first.status(&quick).unwrap().status == JobStatus::Exited
    ));
    assert_eq!(first.status(&quick).unwrap().exit_code, Some(3));
    drop(first);

    // A new manager over the same database stands in for the restarted daemon.
    let second = manager(state.path(), sandbox);
    assert!(second.reconcile().unwrap().is_empty());
    let job = second.status(&long).unwrap();
    assert_eq!(job.status, JobStatus::Running);
    assert!(wait_for(|| second
        .log_tail(&second.status(&long).unwrap(), 100)
        .contains("started")));
    let (killed, stopped) = second.kill_if_running(&long).unwrap();
    assert!(stopped);
    assert_eq!(killed.status, JobStatus::Killed);
    assert!(!second.kill_if_running(&long).unwrap().1);
    assert!(wait_for(|| !ouro_sandbox::is_alive(job.pid)));
}

#[test]
fn a_background_command_or_watch_outlasts_a_busy_database_and_runs_once() {
    for ask in [
        json!({"command": "echo ran>>ran", "background": true}),
        json!({"command": "echo ran>>ran", "wake_on": "exit", "prompt": "look"}),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = Arc::new(Sandbox::detect());
        let jobs = manager(dir.path(), sandbox.clone());
        let free = SandboxSpec::unsandboxed("test");
        let shell = ShellTools::new(dir.path(), free, sandbox, jobs.clone());
        let ran = dir.path().join("ran");
        let other = ArcStore::open(jobs.store().path()).unwrap();
        // #6855 asks for 10 s, which is more than one try waits.
        let started = std::thread::scope(|scope| {
            let starting = other
                .transaction(|_| {
                    let starting = scope.spawn(|| run(&shell, "shell", ask.clone()));
                    std::thread::sleep(std::time::Duration::from_secs(11));
                    assert!(!ran.exists());
                    Ok(starting)
                })
                .unwrap();
            starting.join().unwrap()
        });
        assert!(!started.is_error, "{ask}: {}", started.content);
        let [job] = &jobs.list().unwrap()[..] else {
            panic!("not one job for {ask}");
        };
        assert!(wait_for(
            || jobs.status(&job.job_id).unwrap().status == JobStatus::Exited
        ));
        assert_eq!(std::fs::read_to_string(&ran).unwrap().lines().count(), 1);
    }
}

#[test]
fn reconcile_finalizes_finished_jobs_and_marks_vanished_ones_dead() {
    let state = tempfile::tempdir().unwrap();
    let store = Arc::new(ArcStore::open(&state.path().join("state/ouro.db")).unwrap());
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    let pid = gone.id();
    gone.wait().unwrap();
    let new = |id: &str| NewJob {
        job_id: id.into(),
        pid,
        pgid: Some(pid),
        start_time_ns: 0,
        start_unix_us: None,
        command: "x".into(),
        sandbox_profile: "seatbelt:test".into(),
        log_path: state.path().join("none.log").to_string_lossy().into_owned(),
        source: ouro_arc::Source::default(),
    };
    store.register_job(&new("job-finished")).unwrap();
    store.register_job(&new("job-vanished")).unwrap();
    std::fs::create_dir_all(state.path().join("jobs/job-finished")).unwrap();
    std::fs::write(state.path().join("jobs/job-finished/exit"), "7").unwrap();
    let jobs = JobManager::new(
        store.clone(),
        Arc::new(Sandbox::detect()),
        state.path().join("jobs"),
    );
    assert_eq!(jobs.reconcile().unwrap(), vec!["job-vanished".to_string()]);
    let finished = store.get_job("job-finished").unwrap().unwrap();
    assert_eq!(
        (finished.status, finished.exit_code),
        (JobStatus::Exited, Some(7))
    );
    assert_eq!(
        store.get_job("job-vanished").unwrap().unwrap().status,
        JobStatus::Dead
    );
    assert!(matches!(jobs.status("nope"), Err(JobError::Unknown(_))));
}

struct Scripted(Mutex<VecDeque<Vec<ModelEvent>>>);
impl ModelExecutor for Scripted {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let next = self.0.lock().unwrap().pop_front().unwrap_or_default();
        Ok(Box::new(next.into_iter().map(Ok)))
    }
}

#[test]
fn subagent_spawner_wires_around_the_base_tools_without_a_cycle() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "the answer is 42").unwrap();
    let state = tempfile::tempdir().unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    let shell = ShellTools::new(
        dir.path(),
        spec(),
        sandbox.clone(),
        manager(state.path(), sandbox),
    );
    let base = base_tools(FsTools::new(dir.path()), shell);
    let script = vec![
        vec![
            ModelEvent::Block(ContentBlock::tool_use(
                "r1",
                "read_file",
                json!({"path": "note.txt"}),
            )),
            ModelEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            ModelEvent::TextDelta("42".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ],
    ];
    let spawner = Arc::new(LoopSubagentSpawner::new(SubagentRuntime {
        model: Arc::new(Scripted(Mutex::new(script.into()))),
        tools: base.clone(),
        policy: PolicyEngine::default(),
        hooks: Arc::new(Hooks::empty()),
        redactor: Arc::new(SecretRedactor::new()),
        clock: Arc::new(SystemClock),
        rng: Arc::new(OsRng),
        telemetry: Arc::new(NullSink),
        base: TurnConfig {
            trust: Trust::Own,
            ..TurnConfig::new("b", "s", "outward", "m")
        },
        max_depth: 1,
    }));
    let tools = with_subagents(base, spawner.clone());
    let names: Vec<_> = tools.descriptors().into_iter().map(|d| d.name).collect();
    for want in [
        "shell",
        "read_file",
        "subagent_spawn",
        "subagent_wait",
        "subagent_cancel",
    ] {
        assert!(names.iter().any(|n| n == want), "missing {want}: {names:?}");
    }
    let spawned = run(
        tools.as_ref(),
        "subagent_spawn",
        json!({"task": "find the answer", "allowed_tools": ["read_file"]}),
    );
    assert!(!spawned.is_error, "{}", spawned.content);
    let id = serde_json::from_str::<Value>(&spawned.content).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let result = spawner.wait(&SubagentHandle { id }).unwrap();
    assert_eq!(result.status, SubagentStatus::Completed);
    assert_eq!(result.summary, "42");
    assert_eq!(result.evidence_refs, vec!["r1".to_string()]);
    // A tool outside the base set is refused, never silently dropped.
    assert!(run(tools.as_ref(), "nope", json!({})).is_error);
}

#[test]
fn view_image_rejects_a_damaged_body_without_attaching_it() {
    let workspace = tempfile::tempdir().unwrap();
    let vision = ouro_hands::VisionTools::new(workspace.path());
    let path = workspace.path().join("first.jpg");
    image::RgbImage::new(32, 32).save(&path).unwrap();
    let mut damaged = std::fs::read(&path).unwrap();
    damaged[200..].fill(0x55);
    std::fs::write(&path, damaged).unwrap();
    let bad = run(&vision, "view_image", json!({"path": "first.jpg"}));
    assert!(bad.is_error && bad.media.is_empty(), "{}", bad.content);
    assert!(bad.content.contains("decode") && bad.content.contains("first.jpg"));
}

#[test]
fn view_image_validates_formats_magic_bytes_confinement_and_size_cap() {
    use ouro_hands::VisionTools;
    use ouro_hands::vision::MAX_IMAGE_BYTES;

    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join("shots")).unwrap();

    let pixel = image::RgbImage::new(1, 1);
    for file in ["ui.png", "photo.jpg", "anim.gif", "diagram.webp"] {
        pixel
            .save(workspace.path().join("shots").join(file))
            .unwrap();
    }
    let png = workspace.path().join("shots/ui.png");
    std::fs::copy(&png, workspace.path().join("shots/no_ext")).unwrap();
    std::fs::write(workspace.path().join("shots/empty.png"), b"").unwrap();
    std::fs::write(workspace.path().join("shots/fake.png"), b"not an image").unwrap();
    std::fs::copy(
        workspace.path().join("shots/photo.jpg"),
        workspace.path().join("shots/mismatch.png"),
    )
    .unwrap();

    let mut huge = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    huge.resize((MAX_IMAGE_BYTES + 1) as usize, 0);
    std::fs::write(workspace.path().join("shots/huge.png"), &huge).unwrap();

    let outside_png = outside.path().join("secret.png");
    std::fs::copy(&png, &outside_png).unwrap();

    let vision = VisionTools::new(workspace.path());

    // 1. All four supported formats + extensionless PNG succeed and attach real base64 data URLs.
    for (rel_path, expected_mime) in [
        ("shots/ui.png", "image/png"),
        ("shots/photo.jpg", "image/jpeg"),
        ("shots/anim.gif", "image/gif"),
        ("shots/diagram.webp", "image/webp"),
        ("shots/no_ext", "image/png"),
    ] {
        let out = run(&vision, "view_image", json!({"path": rel_path}));
        assert!(!out.is_error, "{rel_path}: {}", out.content);
        assert_eq!(out.media.len(), 1, "{rel_path}");
        match &out.media[0] {
            ContentBlock::Media {
                handle,
                mime_type,
                alt_text,
            } => {
                assert_eq!(mime_type, expected_mime);
                assert!(
                    handle.starts_with(&format!("data:{expected_mime};base64,")),
                    "{handle}"
                );
                assert_eq!(alt_text.as_deref(), Some(rel_path));
            }
            other => panic!("expected Media block, got {other:?}"),
        }
    }

    // Explicit matching mime_type passes; mismatched mime_type fails.
    let ok_explicit = run(
        &vision,
        "view_image",
        json!({"path": "shots/ui.png", "mime_type": "image/png"}),
    );
    assert!(!ok_explicit.is_error);
    let blank = run(
        &vision,
        "view_image",
        json!({"path": "shots/ui.png", "mime_type": ""}),
    );
    assert!(!blank.is_error);
    let not_text = run(
        &vision,
        "view_image",
        json!({"path": "shots/ui.png", "mime_type": 7}),
    );
    assert!(not_text.is_error);
    let bad_explicit = run(
        &vision,
        "view_image",
        json!({"path": "shots/ui.png", "mime_type": "image/webp"}),
    );
    assert!(bad_explicit.is_error && bad_explicit.media.is_empty());

    // 2. Magic-byte failures, extension mismatch, empty file, and >5 MiB file are rejected.
    for bad in [
        "shots/fake.png",
        "shots/mismatch.png",
        "shots/empty.png",
        "shots/huge.png",
    ] {
        let out = run(&vision, "view_image", json!({"path": bad}));
        assert!(out.is_error, "expected error for {bad}: {}", out.content);
        assert!(out.media.is_empty(), "error outcome must attach no media");
    }

    // 3. Confinement escapes (traversal, absolute path, escaping symlink, dangling symlink) fail closed.
    let traversal = run(&vision, "view_image", json!({"path": "../secret.png"}));
    assert!(traversal.is_error && traversal.content.contains("outside the workspace"));
    let abs = run(
        &vision,
        "view_image",
        json!({"path": outside_png.to_string_lossy()}),
    );
    assert!(abs.is_error && abs.content.contains("outside the workspace"));

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside_png, workspace.path().join("shots/escape.png"))
            .unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("missing.png"),
            workspace.path().join("shots/dangling.png"),
        )
        .unwrap();
        let esc = run(&vision, "view_image", json!({"path": "shots/escape.png"}));
        assert!(esc.is_error && esc.media.is_empty(), "{}", esc.content);
        let dang = run(&vision, "view_image", json!({"path": "shots/dangling.png"}));
        assert!(dang.is_error && dang.media.is_empty(), "{}", dang.content);
    }
}

#[test]
fn a_long_file_is_written_in_parts_and_a_write_says_what_it_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let fs = FsTools::new(dir.path());
    let write = |input: Value| run(&fs, "write_file", input).content;
    let append = |input: Value| run(&fs, "append_file", input).content;
    let first = write(json!({"path": "a.md", "content": "1\n"}));
    assert_eq!(first, "wrote 2 bytes to a.md");
    let next = append(json!({"path": "a.md", "content": "2\n"}));
    assert_eq!(
        next,
        "added 2 bytes on a new line at the end of a.md, after the 2 it had"
    );
    let file = || std::fs::read_to_string(dir.path().join("a.md")).unwrap();
    assert_eq!(file(), "1\n2\n");
    write(json!({"path": "b.md", "content": "1"}));
    for next in ["2", "\n3\n"] {
        append(json!({"path": "b.md", "content": next}));
    }
    let b = std::fs::read_to_string(dir.path().join("b.md")).unwrap();
    assert_eq!(b, "1\n2\n3\n");
    let over = write(json!({"path": "a.md", "content": "3\n"}));
    assert!(
        over.starts_with(
            "overwritten: the 4 bytes this file had are gone, and it now holds only the 2"
        ),
        "{over}"
    );
    assert_eq!(file(), "3\n");
}

#[cfg(unix)]
#[test]
fn real_host_jobs_redirects_reach_its_log() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(base.join("bundle/state/tmp")).unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    if sandbox.select(&spec()).is_err() {
        return;
    }
    let jobs = manager(&base, sandbox);
    let bundle = base.join("bundle");
    let command = "echo one > /dev/stderr; echo two | tee /dev/stderr; exit 3";
    let id = jobs
        .start(&spec().writes(&bundle), command, &bundle, &ctx())
        .unwrap();
    let ended = (0..300).find_map(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let job = jobs.status(&id).unwrap();
        (job.status != JobStatus::Running).then_some(job)
    });
    let ended = ended.expect("the job ends");
    let log = jobs.log_tail(&ended, 1_000);
    assert_eq!(ended.exit_code, Some(3), "{log}");
    assert!(log.contains("two") && !log.contains("denied"), "{log}");
}

#[cfg(unix)]
#[test]
fn real_host_shell_writes_nowhere_else_once_its_temp_folder_is_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let (bundle, other) = (base.join("bundle"), base.join("other"));
    for folder in ["bundle/state/tmp", "bundle/habits", "other"] {
        std::fs::create_dir_all(base.join(folder)).unwrap();
    }
    let sandbox = Arc::new(Sandbox::detect());
    if sandbox.select(&spec()).is_err() {
        return;
    }
    let jobs = manager(&base, sandbox.clone());
    let shell = ShellTools::new(bundle.clone(), spec(), sandbox, jobs);
    let run = |trust: Trust, command: &str| {
        let call = ToolCall {
            id: "c1".into(),
            name: "shell".into(),
            input: json!({"command": command}),
        };
        shell.execute(&call, &ToolContext { trust, ..ctx() })
    };
    let temp = bundle.join("state/tmp");
    let nothing_in = |folder: &Path, by: &str| {
        let left: Vec<_> = std::fs::read_dir(folder).unwrap().flatten().collect();
        assert!(left.is_empty(), "{by}: {left:?}");
    };
    for led_to in [&other, &bundle.join("habits")] {
        let to = led_to.display();
        run(Trust::Own, &format!("rm -rf $TMPDIR; ln -s {to} $TMPDIR"));
        for trust in [Trust::Own, Trust::Friend] {
            run(trust, &format!("echo x > {to}/a; echo x > $TMPDIR/b"));
        }
        nothing_in(led_to, "a link a command made");
        assert!(temp.symlink_metadata().unwrap().is_dir());
        // A link that something else left there.
        let _ = std::fs::remove_dir_all(&temp);
        let _ = std::fs::remove_file(&temp);
        std::os::unix::fs::symlink(led_to, &temp).unwrap();
        for trust in [Trust::Own, Trust::Friend] {
            let said = run(trust, &format!("echo x > {to}/a; echo x > $TMPDIR/b"));
            assert!(said.is_error, "{}", said.content);
        }
        nothing_in(led_to, "a link left there");
        std::fs::remove_file(&temp).unwrap();
        let said = run(Trust::Own, "echo x > $TMPDIR/a && cat $TMPDIR/a");
        assert!(!said.is_error, "{}", said.content);
    }
}

#[cfg(unix)]
#[test]
fn real_host_jobs_log_is_what_the_job_said() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    for folder in ["bundle/state/tmp", "other"] {
        std::fs::create_dir_all(base.join(folder)).unwrap();
    }
    std::fs::write(base.join("other/theirs.txt"), "not yours").unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    if sandbox.select(&spec()).is_err() {
        return;
    }
    let jobs = manager(&base, sandbox.clone());
    let shell = ShellTools::new(base.join("bundle"), spec(), sandbox, jobs);
    let call = |name: &str, input: Value| {
        let call = ToolCall {
            id: "c1".into(),
            name: name.into(),
            input,
        };
        let own = ToolContext {
            trust: Trust::Own,
            ..ctx()
        };
        shell.execute(&call, &own).content
    };
    // The job learns its own name from the next command.
    let command = format!(
        "echo its own words; for i in $(seq 300); do [ -s $TMPDIR/id ] && break; sleep 0.1; done; \
         [ -s $TMPDIR/id ] || exit 4; log={0}/jobs/$(cat $TMPDIR/id)/out.log; rm $log; ln -s {0}/other/theirs.txt $log; exit 3",
        base.display()
    );
    let started = call("shell", json!({"command": command, "background": true}));
    let started: Value = serde_json::from_str(&started).unwrap();
    let id = started["job_id"].as_str().unwrap();
    call(
        "shell",
        json!({"command": format!("echo {id} > $TMPDIR/id")}),
    );
    let ended = (0..300).find_map(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let said: Value = serde_json::from_str(&call("job_status", json!({"job_id": id}))).unwrap();
        (said["status"] != "running").then_some(said)
    });
    let ended = ended.expect("the job ends");
    assert_eq!(ended["exit_code"], 3, "{ended}");
    let log = ended["log_tail"].as_str().unwrap();
    assert!(
        log.starts_with("its own words") && !log.contains("not yours"),
        "{ended}"
    );
}

/// A link or a pipe in the place of a job's log or exit code is neither followed nor waited on.
#[cfg(unix)]
#[test]
fn a_jobs_files_are_read_only_when_they_are_plain_files() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(ArcStore::open(&dir.path().join("ouro.db")).unwrap());
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    let pid = gone.id();
    gone.wait().unwrap();
    let theirs = dir.path().join("theirs.txt");
    std::fs::write(&theirs, "7").unwrap();
    for id in ["linked", "piped"] {
        let folder = dir.path().join("jobs").join(id);
        std::fs::create_dir_all(&folder).unwrap();
        for file in ["out.log", "exit"].map(|file| folder.join(file)) {
            if id == "linked" {
                std::os::unix::fs::symlink(&theirs, &file).unwrap();
            } else {
                let made = std::process::Command::new("mkfifo").arg(&file).status();
                assert!(made.unwrap().success());
            }
        }
        let job = NewJob {
            job_id: id.into(),
            pid,
            pgid: Some(pid),
            start_time_ns: 0,
            start_unix_us: None,
            command: "x".into(),
            sandbox_profile: "seatbelt:test".into(),
            log_path: folder.join("out.log").to_string_lossy().into_owned(),
            source: ouro_arc::Source::default(),
        };
        store.register_job(&job).unwrap();
        let sandbox = Arc::new(Sandbox::detect());
        let jobs = JobManager::new(store.clone(), sandbox, dir.path().join("jobs"));
        let job = jobs.status(id).unwrap();
        assert_eq!((job.status, job.exit_code), (JobStatus::Dead, None), "{id}");
        assert_eq!(jobs.log_tail(&job, 100), "", "{id}");
    }
}

#[cfg(unix)]
#[test]
fn real_host_turn_stays_out_of_what_its_open_folder_became_a_link_to() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let (open, other) = (base.join("open"), base.join("other"));
    for folder in ["bundle/state/tmp", "open", "other"] {
        std::fs::create_dir_all(base.join(folder)).unwrap();
    }
    std::fs::write(other.join("theirs.txt"), "not yours").unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    if sandbox.select(&spec()).is_err() {
        return;
    }
    let place = ouro_hands::Place::new(&open, base.join("bundle"), None);
    let shell = ShellTools::new(
        place.clone(),
        spec(),
        sandbox.clone(),
        manager(&base, sandbox),
    );
    let files = FsTools::new(place);
    let call = |name: &str, input: Value| {
        let call = ToolCall {
            id: "c1".into(),
            name: name.into(),
            input,
        };
        let own = ToolContext {
            trust: Trust::Own,
            ..ctx()
        };
        match name {
            "shell" => shell.execute(&call, &own),
            _ => files.execute(&call, &own),
        }
    };
    let (at, to) = (open.display(), other.display());
    let reach = |by: &str| {
        for said in [
            call("shell", json!({"command": format!("cat {to}/theirs.txt")})),
            call("shell", json!({"command": format!("echo x > {to}/a")})),
            call("shell", json!({"command": "echo x > a; cat theirs.txt"})),
            call("read_file", json!({"path": "theirs.txt"})),
            call("write_file", json!({"path": "b", "content": "x"})),
        ] {
            assert!(
                !said.content.contains("not yours"),
                "{by}: {}",
                said.content
            );
        }
        let listed = call("glob", json!({"pattern": "*.txt"})).content;
        assert!(!listed.contains("theirs.txt"), "{by}: {listed}");
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 1, "{by}");
    };
    for swap in [
        format!("cd /; rm -rf {at}; ln -s {to} {at}"),
        format!("cd /; mv {at} $TMPDIR/was; ln -s {to} {at}"),
    ] {
        call("shell", json!({"command": swap}));
        reach(&swap);
        assert!(open.symlink_metadata().unwrap().is_dir(), "{swap}");
    }
    // Something else put the link there.
    let _ = std::fs::remove_dir_all(&open);
    let _ = std::fs::remove_file(&open);
    std::os::unix::fs::symlink(&other, &open).unwrap();
    reach("a link left there");
    let said = call("read_file", json!({"path": "theirs.txt"}));
    assert!(
        said.is_error && said.content.contains("link"),
        "{}",
        said.content
    );
    std::fs::remove_file(&open).unwrap();
    std::fs::create_dir(&open).unwrap();
    let said = call(
        "shell",
        json!({"command": "ls && cd $TMPDIR && mkdir a && echo x > a/b && mv a c && rm -r c"}),
    );
    assert!(!said.is_error, "{}", said.content);
}

/// An editor's workspace with a repository, a worktree's `.git` file, a repository inside it, a
/// submodule's own folder and one laid out as a bare repository, beside an agent's bundle.
fn editors_workspace(dir: &Path) -> ouro_hands::Place {
    let work = dir.join("work");
    for file in [
        ".git/HEAD",
        ".git/config",
        ".git/config.worktree",
        ".git/hooks/pre-push.sample",
        ".git/modules/part/config",
        "part/.git",
        "tree/.git",
        "inner/deep/.git/config",
        "plain/store/HEAD",
        "plain/store/config",
        "plain/store/tree/.git",
        "plain/store/tree/src/main.rs",
        "src/main.rs",
    ] {
        let path = work.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let held = if file.ends_with("HEAD") {
            "ref: refs/heads/main"
        } else {
            "as it was"
        };
        std::fs::write(path, held).unwrap();
    }
    std::fs::create_dir_all(dir.join("bundle/state/tmp")).unwrap();
    ouro_hands::Place::new(work, dir.join("bundle"), None)
}

/// Every file under `dir` with what it holds and, where the sandbox has a say over it, its mode.
fn all_files(dir: &Path) -> std::collections::BTreeMap<std::path::PathBuf, String> {
    let mut found = std::collections::BTreeMap::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(folder) = open.pop() {
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            match entry.file_type().unwrap().is_dir() {
                true => open.push(entry.path()),
                false => {
                    let held = std::fs::read_to_string(entry.path()).unwrap_or_default();
                    #[cfg(target_os = "macos")]
                    let held = {
                        use std::os::unix::fs::PermissionsExt;
                        format!(
                            "{held} {:o}",
                            entry.metadata().unwrap().permissions().mode()
                        )
                    };
                    found.insert(entry.path(), held);
                }
            }
        }
    }
    found
}

fn at(trust: Trust) -> ToolContext {
    ToolContext { trust, ..ctx() }
}

#[test]
fn the_file_tools_leave_a_repositorys_own_files_alone_below_family() {
    let dir = tempfile::tempdir().unwrap();
    let place = editors_workspace(dir.path());
    let work = dir.path().join("work");
    let before = all_files(&work);
    let tools = FsTools::new(place.clone());
    let write = |trust: Trust, path: &str| {
        let call = ToolCall {
            id: "c1".into(),
            name: "write_file".into(),
            input: json!({"path": path, "content": "x"}),
        };
        tools.execute(&call, &at(trust))
    };
    for trust in [Trust::Friend, Trust::Own] {
        for path in [
            ".git/config",
            ".GIT/config",
            "src/../.git/config",
            ".git/config.worktree",
            ".git/hooks/pre-push",
            ".git/modules/part/config",
            "part/.git",
            "tree/.git",
            "inner/deep/.git/config",
            "src/.git",
            "src/.git/config",
            "plain/store/config",
            "plain/store/hooks/pre-push",
            "src/HEAD",
            "src/head",
            "src/HEAD::$DATA",
            "src/HEAD.",
            "src/.git::$INDEX_ALLOCATION/config",
            "plain/store/tree/.git",
            "plain/store/tree/HEAD",
            "plain/store/tree/new/.git/config",
        ] {
            let said = write(trust, path);
            assert!(said.is_error, "{trust:?} {path}: {}", said.content);
            // Windows itself turns these spellings away first.
            let odd = cfg!(windows) && (path.contains("::") || path.ends_with('.'));
            assert!(
                said.content.contains("--trust family") || odd,
                "{}",
                said.content
            );
        }
    }
    assert_eq!(all_files(&work), before);
    // A file that only shares the name, as `head` does on a disk that ignores case.
    std::fs::create_dir(work.join("bin")).unwrap();
    std::fs::write(work.join("bin/HEAD"), "#!/bin/sh\n").unwrap();
    for path in [
        "bin/tool",
        "src/lib.rs",
        "src/header.rs",
        ".gitignore",
        "plain/a.txt",
        "plain/store/tree/src/main.rs",
        "plain/store/tree/new/a.txt",
    ] {
        let said = write(Trust::Own, path);
        assert!(!said.is_error, "{path}: {}", said.content);
    }
    assert!(!write(Trust::Family, ".git/config").is_error);
    // An editor that opens a folder inside a repository's own.
    let hooks = work.join("plain/store/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let inside = FsTools::new(ouro_hands::Place::new(
        hooks,
        dir.path().join("bundle"),
        None,
    ));
    let call = ToolCall {
        id: "c1".into(),
        name: "write_file".into(),
        input: json!({"path": "pre-push", "content": "x"}),
    };
    assert!(inside.execute(&call, &at(Trust::Own)).is_error);
}

#[cfg(unix)]
#[test]
fn real_host_shell_leaves_an_editors_repositories_alone_below_family() {
    let dir = tempfile::tempdir().unwrap();
    let place = editors_workspace(dir.path());
    let work = dir.path().join("work");
    let state = tempfile::tempdir().unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    if sandbox.select(&spec()).is_err() {
        return;
    }
    let jobs = manager(state.path(), sandbox.clone());
    let shell = ShellTools::new(place.clone(), spec(), sandbox, jobs);
    let run = |trust: Trust, command: &str| {
        let call = ToolCall {
            id: "c1".into(),
            name: "shell".into(),
            input: json!({"command": command}),
        };
        shell.execute(&call, &at(trust))
    };
    let before = all_files(&work);
    for trust in [Trust::Friend, Trust::Own] {
        for command in [
            "echo x > .git/config",
            "echo x > .GIT/config",
            "echo x > .git/config.worktree",
            "echo x > .git/hooks/pre-push",
            "chmod +x .git/hooks/pre-push.sample; echo x > .git/hooks/pre-push.sample",
            "echo x > .git/modules/part/config",
            "echo x > part/.git",
            "rm tree/.git",
            "echo x > inner/deep/.git/config",
            "mv .git old",
            "mv inner/deep/.git inner/deep/old",
            "mkdir src/.git && echo x > src/.git/config",
            "mkdir src/new && echo x > src/new/config && mv src/new src/.git",
            "ln -s inner src/.git",
            "ln .git/config src/same && echo x > src/same",
            "ln .git/config $TMPDIR/same && echo x > $TMPDIR/same",
            "mv .git $TMPDIR/git",
            // Landlock has no say over permissions.
            if cfg!(target_os = "macos") {
                "chmod 000 plain"
            } else {
                "true"
            },
            "echo x > plain/store/tree/src/main.rs",
            "echo x > plain/store/config",
            "mv plain/store plain/moved",
            "mv plain moved && echo x > moved/store/config",
            "rm -r plain/store",
            "echo x > src/HEAD",
            "echo x > src/a; mv src/a src/HEAD",
        ] {
            run(trust, command);
            assert_eq!(all_files(&work), before, "{trust:?}: {command}");
            assert!(!work.join("src/.git").exists(), "{command}");
            let spare = all_files(&dir.path().join("bundle/state/tmp"));
            assert!(!spare.keys().any(|p| p.ends_with("same")), "{command}");
        }
        let said = run(trust, "echo x > src/main.rs");
        assert!(
            said.is_error && said.content.contains("--trust family"),
            "{}",
            said.content
        );
        let said = run(trust, "echo x > $TMPDIR/a && cat $TMPDIR/a src/main.rs");
        assert!(!said.is_error, "{}", said.content);
    }
    let build = r"mkdir -p $TMPDIR/copy && cp -R src $TMPDIR/copy && cd $TMPDIR/copy && printf 'all:\n\tcat src/main.rs > built\n' > Makefile && make && cat built";
    // The Xcode app's tools don't start in the sandbox; Apple's Command Line Tools do.
    let tools = "export DEVELOPER_DIR=/Library/Developer/CommandLineTools; ";
    let build = [if cfg!(target_os = "macos") { tools } else { "" }, build].concat();
    let said = run(Trust::Own, &build);
    assert!(said.content.contains("as it was"), "{}", said.content);
    assert!(!run(Trust::Family, "echo x > .git/config").is_error);
}
