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
use std::time::{Duration, Instant};

fn ctx() -> ToolContext {
    ToolContext {
        bundle_id: "b".into(),
        session_id: "s".into(),
        trust: Trust::Own,
        approved: false,
        subagent_depth: 0,
        action_key: None,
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

fn manager(dir: &Path, sandbox: Arc<Sandbox>) -> Arc<JobManager> {
    let store = Arc::new(ArcStore::open(&dir.join("state/ouro.db")).unwrap());
    Arc::new(JobManager::new(store, sandbox, dir.join("jobs")))
}

fn spec() -> SandboxSpec {
    SandboxSpec::locked_down("workspace").network(NetworkScope::Deny)
}

fn can_sandbox(work: &Path) -> bool {
    Sandbox::detect()
        .select(&spec().reads(work).writes(work))
        .is_ok()
}

fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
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
test "$0" = /bin/sh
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
        .start(&spec, "echo started; sleep 60", work.path(), "s")
        .unwrap();
    let quick = first
        .start(&spec, "echo quick; exit 3", work.path(), "s")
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
    let killed = second.kill(&long).unwrap();
    assert_eq!(killed.status, JobStatus::Killed);
    assert!(wait_for(|| !ouro_sandbox::is_alive(job.pid)));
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
        command: "x".into(),
        sandbox_profile: "seatbelt:test".into(),
        log_path: state.path().join("none.log").to_string_lossy().into_owned(),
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
fn view_image_validates_formats_magic_bytes_confinement_and_size_cap() {
    use ouro_hands::VisionTools;
    use ouro_hands::vision::MAX_IMAGE_BYTES;

    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join("shots")).unwrap();

    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
    let jpg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F'];
    let gif_bytes = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec();
    let webp_bytes = b"RIFF\x10\x00\x00\x00WEBPVP8 \x04\x00\x00\x00".to_vec();

    std::fs::write(workspace.path().join("shots/ui.png"), &png_bytes).unwrap();
    std::fs::write(workspace.path().join("shots/photo.jpg"), &jpg_bytes).unwrap();
    std::fs::write(workspace.path().join("shots/anim.gif"), &gif_bytes).unwrap();
    std::fs::write(workspace.path().join("shots/diagram.webp"), &webp_bytes).unwrap();
    std::fs::write(workspace.path().join("shots/no_ext"), &png_bytes).unwrap();
    std::fs::write(workspace.path().join("shots/empty.png"), b"").unwrap();
    std::fs::write(workspace.path().join("shots/fake.png"), b"not an image").unwrap();
    std::fs::write(workspace.path().join("shots/mismatch.png"), &jpg_bytes).unwrap();

    let mut huge = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    huge.resize((MAX_IMAGE_BYTES + 1) as usize, 0);
    std::fs::write(workspace.path().join("shots/huge.png"), &huge).unwrap();

    let outside_png = outside.path().join("secret.png");
    std::fs::write(&outside_png, &png_bytes).unwrap();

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
        .start(&spec().writes(&bundle), command, &bundle, "s1")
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

/// Runs the test `name` again in a process of its own with `umask`; true in that process.
#[cfg(unix)]
fn under_umask(umask: &str, name: &str) -> bool {
    const INSIDE: &str = "OURO_TEST_UMASK";
    if std::env::var(INSIDE).is_ok_and(|inside| inside == umask) {
        return true;
    }
    let output = std::process::Command::new("/bin/sh")
        .env(INSIDE, umask)
        .args(["-c", r#"umask "$1" && exec "$2" --exact "$3""#, "ouro-test"])
        .arg(umask)
        .arg(std::env::current_exe().unwrap())
        .arg(format!("tools::{name}"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// #4097: only the agent's own files stay private when the daemon's umask is.
#[cfg(unix)]
#[test]
fn new_files_in_a_checkout_get_normal_modes_and_the_agents_own_stay_private() {
    if !under_umask(
        "077",
        "new_files_in_a_checkout_get_normal_modes_and_the_agents_own_stay_private",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().canonicalize().unwrap();
    let (bundle, outside) = (top.join("me.ouro"), top.join("checkout"));
    std::fs::create_dir_all(bundle.join("state")).unwrap();
    std::fs::create_dir_all(bundle.join("work/repo/.git")).unwrap();
    std::fs::create_dir_all(bundle.join("state/tmp/repo/.git")).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("already"), "private").unwrap();

    let place = || Place::new(&bundle, &bundle, None);
    let (files, patches) = (FsTools::new(place()), PatchTools::new(place()));
    let family = ToolContext {
        trust: Trust::Family,
        ..ctx()
    };
    let call = |tools: &dyn ToolExecutor, name: &str, input: Value| {
        let call = ToolCall {
            id: "c".into(),
            name: name.into(),
            input,
        };
        let out = tools.execute(&call, &family);
        assert!(!out.is_error, "{name}: {}", out.content);
    };
    let write = |tool: &str, path: &Path| {
        call(&files, tool, json!({"path": path, "content": "x\n"}));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "x\n");
    };
    let add = |path: &Path| {
        let path = path.display();
        let patch = format!("*** Begin Patch\n*** Add File: {path}\n+x\n*** End Patch\n");
        call(&patches, "apply_patch", json!({"patch": patch}));
    };

    for repo in [&outside, &bundle.join("work/repo")] {
        write("write_file", &repo.join("new/deep/written"));
        write("append_file", &repo.join("appended"));
        add(&repo.join("patched/file"));
        for file in ["new/deep/written", "appended", "patched/file"] {
            assert_eq!(mode_of(&repo.join(file)), 0o644, "{file}");
        }
        for made in ["new", "new/deep", "patched"] {
            assert_eq!(mode_of(&repo.join(made)), 0o755, "{made}");
        }
    }
    for own in ["note.md", "diary/today.md", "state/own", "state/tmp/repo/x"] {
        write("write_file", &bundle.join(own));
        assert_eq!(mode_of(&bundle.join(own)), 0o600, "{own}");
    }
    assert_eq!(mode_of(&bundle.join("diary")), 0o700);
    call(
        &files,
        "write_file",
        json!({"path": outside.join("already"), "content": "x"}),
    );
    assert_eq!(mode_of(&outside.join("already")), 0o600);

    // A private file a patch moves stays private, and one from a checkout becomes private among
    // the agent's own.
    let (moved, own) = (outside.join("moved"), bundle.join("diary/moved"));
    for (from, to) in [("already", &moved), ("appended", &own)] {
        let patch = format!(
            "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-x\n+y\n*** End Patch\n",
            outside.join(from).display(),
            to.display()
        );
        call(&patches, "apply_patch", json!({"patch": patch}));
        assert_eq!(mode_of(to), 0o600, "{from}");
    }

    // One a patch deletes is put back private when the rest can't be written: `z` can't be both
    // a file and a folder.
    let patch = format!(
        "*** Begin Patch\n*** Delete File: {}\n*** Add File: {z}\n+x\n*** Add File: {z}/file\n+x\n*** End Patch\n",
        moved.display(),
        z = outside.join("z").display()
    );
    let refused = patches.apply(&patch, &family).unwrap_err();
    assert!(refused.contains("rolled back"), "{refused}");
    assert!(std::fs::read_to_string(&moved).unwrap().starts_with('y'));
    assert_eq!(mode_of(&moved), 0o600);

    // So does one the patch edits before it moves it.
    let twice = outside.join("twice");
    let patch = format!(
        "*** Begin Patch\n*** Update File: {from}\n@@\n-y\n+w\n*** Update File: {from}\n*** Move to: {}\n@@\n-w\n+y\n*** End Patch\n",
        twice.display(),
        from = moved.display()
    );
    call(&patches, "apply_patch", json!({"patch": patch}));
    assert_eq!(mode_of(&twice), 0o600);
    let moved = twice;

    // A new file takes no mode from one that was moved there and deleted earlier in the patch.
    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n*** Move to: {again}\n@@\n-y\n+z\n*** Delete File: {again}\n*** Add File: {again}\n+new\n*** End Patch\n",
        moved.display(),
        again = outside.join("again").display()
    );
    call(&patches, "apply_patch", json!({"patch": patch}));
    assert_eq!(mode_of(&outside.join("again")), 0o644);

    // The agent's own work opens files without following links, and gets the same modes.
    let repo = bundle.join("work/repo");
    let call = |tools: &dyn ToolExecutor, name: &str, input: Value| {
        let out = run(tools, name, input);
        assert!(!out.is_error, "{name}: {}", out.content);
    };
    for (tool, file) in [
        ("write_file", "own/deep/written"),
        ("append_file", "own-appended"),
    ] {
        let path = repo.join(file);
        call(&files, tool, json!({"path": path, "content": "x\n"}));
        assert_eq!(mode_of(&path), 0o644, "{file}");
    }
    for made in ["own", "own/deep"] {
        assert_eq!(mode_of(&repo.join(made)), 0o755, "{made}");
    }
    let note = bundle.join("own/note.md");
    call(
        &files,
        "write_file",
        json!({"path": note, "content": "x\n"}),
    );
    assert_eq!(
        (mode_of(&note), mode_of(&bundle.join("own"))),
        (0o600, 0o700)
    );
    let moved = repo.join("moved/note.md");
    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-x\n+y\n*** End Patch\n",
        note.display(),
        moved.display()
    );
    call(&patches, "apply_patch", json!({"patch": patch}));
    assert_eq!(
        (mode_of(&moved), mode_of(&repo.join("moved"))),
        (0o600, 0o755)
    );
}

/// #4097: 644 and 755 whatever the umask, so a loose one doesn't let everyone write.
#[cfg(unix)]
#[test]
fn new_files_in_a_checkout_are_not_writable_by_others_under_an_open_umask() {
    if !under_umask(
        "000",
        "new_files_in_a_checkout_are_not_writable_by_others_under_an_open_umask",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let top = dir.path().canonicalize().unwrap();
    let bundle = top.join("me.ouro");
    let checkout = bundle.join("work/repo");
    std::fs::create_dir_all(checkout.join(".git")).unwrap();
    let files = FsTools::new(Place::new(&bundle, &bundle, None));
    for (trust, folder) in [(Trust::Family, "family"), (Trust::Own, "own")] {
        let made = checkout.join(folder);
        let call = ToolCall {
            id: "c".into(),
            name: "write_file".into(),
            input: json!({"path": made.join("file"), "content": "x"}),
        };
        let out = files.execute(&call, &ToolContext { trust, ..ctx() });
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(mode_of(&made.join("file")), 0o644, "{trust:?}");
        assert_eq!(mode_of(&made), 0o755, "{trust:?}");
    }
}

/// #4098: the daemon's umask is an ordinary one on most machines.
#[cfg(unix)]
#[test]
fn the_database_and_job_files_are_private_under_an_ordinary_umask() {
    if !under_umask(
        "022",
        "the_database_and_job_files_are_private_under_an_ordinary_umask",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("me.ouro/state");
    let store = Arc::new(ArcStore::open(&state.join("ouro.db")).unwrap());
    let sandbox = Arc::new(Sandbox::with_capabilities(ouro_sandbox::Capabilities {
        os: ouro_sandbox::HostOs::current(),
        native: None,
        containers: vec![],
    }));
    let jobs = Arc::new(JobManager::new(
        store.clone(),
        sandbox.clone(),
        state.join("jobs"),
    ));
    let shell = ShellTools::new(dir.path(), spec(), sandbox, jobs.clone());
    let owner = ToolContext {
        trust: Trust::Family,
        ..ctx()
    };
    let call = ToolCall {
        id: "c".into(),
        name: "shell".into(),
        input: json!({"command": "echo secret", "background": true}),
    };
    let out = shell.execute(&call, &owner);
    assert!(!out.is_error, "{}", out.content);
    let body: Value = serde_json::from_str(&out.content).unwrap();
    let id = body["job_id"].as_str().unwrap();
    let job = || jobs.store().get_job(id).unwrap().unwrap();
    assert!(wait_for(|| job().status == JobStatus::Exited));
    // One asked for by path makes the folder first, before a nightly one does.
    store
        .backup_to(&store.backups_dir().join("asked.db"))
        .unwrap();
    let backup = store.online_backup(1).unwrap().backup.path;

    for file in ["ouro.db", "ouro.db-wal", "ouro.db-shm"] {
        assert_eq!(mode_of(&state.join(file)), 0o600, "{file}");
    }
    assert_eq!(mode_of(&backup), 0o600);
    let log = job().log_path;
    let folder = Path::new(&log).parent().unwrap();
    assert_eq!(mode_of(Path::new(&log)), 0o600);
    assert_eq!(mode_of(&folder.join("exit")), 0o600);
    for private in [
        folder,
        &state,
        &state.join("jobs"),
        backup.parent().unwrap(),
    ] {
        assert_eq!(mode_of(private), 0o700, "{}", private.display());
    }
}
