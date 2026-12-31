use ouro_arc::{ArcStore, JobStatus};
use ouro_core::{ToolContext, Trust};
use ouro_hands::JobManager;
use ouro_sandbox::{Sandbox, SandboxSpec, inspect_process, is_alive};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn escaped_workers_job_kill() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
    let jobs = JobManager::new(store, Arc::new(Sandbox::detect()), dir.path().join("jobs"));
    let timeout = [
        Path::new("/usr/bin/timeout").to_path_buf(),
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("fixture-timeout"),
    ]
    .into_iter()
    .find(|path| path.is_file())
    .expect("GNU timeout fixture");
    let script = format!(
        r#"{} 60 /bin/sh -c 'echo "$PPID $$" > workers; exec /bin/sleep 60'; :"#,
        timeout.display(),
    );
    let ctx = ToolContext {
        bundle_id: "fixture".into(),
        session_id: "fixture".into(),
        trust: Trust::Own,
        approved: false,
        subagent_depth: 0,
        action_key: None,
    };
    let id = jobs
        .start(
            &SandboxSpec::unsandboxed("fixture"),
            &script,
            dir.path(),
            &ctx,
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let pids: Vec<u32> = loop {
        if let Ok(text) = std::fs::read_to_string(dir.path().join("workers")) {
            let parsed: Result<Vec<_>, _> = text.split_whitespace().map(str::parse).collect();
            if let Ok(pids) = parsed
                && pids.len() == 2
            {
                break pids;
            }
        }
        assert!(Instant::now() < deadline, "job did not become ready");
        std::thread::sleep(Duration::from_millis(10));
    };
    let identities: Vec<_> = pids
        .iter()
        .map(|&pid| (pid, inspect_process(pid).unwrap().unwrap().start_token))
        .collect();
    let (record, killed) = jobs.kill_if_running(&id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while pids.iter().copied().any(is_alive) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let survivors: Vec<_> = pids.iter().copied().filter(|&pid| is_alive(pid)).collect();
    for (pid, start) in identities {
        if inspect_process(pid)
            .unwrap()
            .is_some_and(|info| info.start_token == start && !info.zombie)
        {
            assert!(
                Command::new("/bin/kill")
                    .args(["-KILL", &pid.to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
    eprintln!(
        "job status={:?}, killed={killed}, workers={pids:?}, survivors={survivors:?}",
        record.status
    );
    assert!(killed && record.status == JobStatus::Killed && survivors.is_empty());
    assert!(
        !jobs.kill_if_running(&id).unwrap().1,
        "a repeated stop changed the outcome"
    );
}
