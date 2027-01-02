use ouro_arc::{ArcStore, JobStatus};
use ouro_core::exec::*;
use ouro_hands::*;
use ouro_sandbox::{NetworkScope, Sandbox, SandboxSpec};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Runs the test `name` again in a process of its own with `umask`; true in that process.
pub fn under_umask(umask: &str, name: &str) -> bool {
    const INSIDE: &str = "OURO_TEST_UMASK";
    if std::env::var(INSIDE).is_ok_and(|inside| inside == umask) {
        return true;
    }
    let output = std::process::Command::new("/bin/sh")
        .env(INSIDE, umask)
        .args(["-c", r#"umask "$1" && exec "$2" --exact "$3""#, "ouro-test"])
        .arg(umask)
        .arg(std::env::current_exe().unwrap())
        .arg(format!("private_files::{name}"))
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

pub fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// #4098: the daemon's umask is an ordinary one on most machines.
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
    let shell = ShellTools::new(
        dir.path(),
        SandboxSpec::locked_down("workspace").network(NetworkScope::Deny),
        sandbox,
        jobs.clone(),
    );
    let owner = ToolContext {
        trust: Trust::Family,
        bundle_id: "b".into(),
        session_id: "s".into(),
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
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
    let end = Instant::now() + Duration::from_secs(20);
    while job().status != JobStatus::Exited {
        assert!(Instant::now() < end, "the job never ended");
        std::thread::sleep(Duration::from_millis(50));
    }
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
    assert_eq!(mode_of(Path::new(&log)), 0o600);
    assert_eq!(mode_of(&Path::new(&log).with_file_name("exit")), 0o600);
    for private in [&state, &state.join("jobs"), backup.parent().unwrap()] {
        assert_eq!(mode_of(private), 0o700, "{}", private.display());
    }
}

#[test]
fn what_an_owners_command_prints_is_private_under_an_ordinary_umask() {
    if !under_umask(
        "022",
        "what_an_owners_command_prints_is_private_under_an_ordinary_umask",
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
    let kept = state.join("jobs");
    let jobs = JobManager::new(store, sandbox, kept.clone());
    // Names what another account may read while it runs, then counts the files.
    let command = format!(
        r"find '{0}' \( -perm -040 -o -perm -004 \); find '{0}' -type f | wc -l",
        kept.display()
    );
    let cancel = ouro_core::CancelToken::new();
    let ran = jobs.run_as_owner(&command, dir.path(), "s", vec![], &cancel);
    assert_eq!(ran.unwrap().stdout.trim(), "2");
    assert_eq!(mode_of(&kept), 0o700);
}

#[test]
fn an_owners_command_marks_output_that_exceeds_the_capture_limit() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(ArcStore::open(&dir.path().join("ouro.db")).unwrap());
    let sandbox = Arc::new(Sandbox::with_capabilities(ouro_sandbox::Capabilities {
        os: ouro_sandbox::HostOs::current(),
        native: None,
        containers: vec![],
    }));
    let jobs = JobManager::new(store, sandbox, dir.path().join("jobs"));
    let cap = ouro_sandbox::Limits::default().max_capture_bytes;
    std::fs::write(dir.path().join("large"), vec![b'x'; cap + 1]).unwrap();
    for (command, stderr) in [("cat large", false), ("cat large >&2", true)] {
        let ran = jobs
            .run_as_owner(
                command,
                dir.path(),
                "s",
                vec![],
                &ouro_core::CancelToken::new(),
            )
            .unwrap();
        assert_eq!(ran.exit_code, Some(0));
        assert_eq!(ran.stdout_truncated, !stderr);
        assert_eq!(ran.stderr_truncated, stderr);
        let text = if stderr { ran.stderr } else { ran.stdout };
        assert!(text.ends_with(&format!("[Output cut off after {cap} bytes.]")));
    }
}
