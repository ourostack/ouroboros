use ouro_arc::{ArcStore, JobStatus};
use ouro_core::{ToolContext, Trust};
use ouro_hands::JobManager;
use ouro_sandbox::{Sandbox, SandboxSpec, inspect_process};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[path = "../../../test-support/escaped_command.rs"]
mod escaped_command;

#[test]
fn escaped_workers_job_kill() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
    let jobs = JobManager::new(store, Arc::new(Sandbox::detect()), dir.path().join("jobs"));
    let script = escaped_command::command();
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

            #[cfg(target_os = "macos")]
            #[test]
            fn escaped_workers_recovered_job_refuses_same_second_replacement_and_legacy_record() {
                use ouro_arc::NewJob;
                use std::os::unix::process::CommandExt;
                let dir = tempfile::tempdir().unwrap();
                let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
                let job_dir = dir.path().join("jobs").join("recovered");
                std::fs::create_dir_all(&job_dir).unwrap();
                let mut child = std::process::Command::new("/bin/sleep")
                    .arg("12")
                    .process_group(0)
                    .spawn()
                    .unwrap();
                let (seconds, micros) = ouro_sandbox::inspect_process_birth(child.id())
                    .unwrap()
                    .unwrap();
                let legacy = inspect_process(child.id()).unwrap().unwrap().start_token;
                let birth = job_dir.join("birth");
                let mut original = seconds.to_le_bytes().to_vec();
                original.extend_from_slice(&(micros ^ 1).to_le_bytes());
                std::fs::write(&birth, original).unwrap();
                store
                    .register_job(&NewJob {
                        job_id: "recovered".into(),
                        pid: child.id(),
                        pgid: Some(child.id()),
                        start_time_ns: legacy & i64::MAX as u64,
                        command: "sleep 12".into(),
                        sandbox_profile: "none:fixture".into(),
                        log_path: job_dir.join("out.log").to_string_lossy().into_owned(),
                    })
                    .unwrap();
                let jobs =
                    JobManager::new(store, Arc::new(Sandbox::detect()), dir.path().join("jobs"));
                let refused = jobs.kill_if_running("recovered").is_err();
                let untouched = child.try_wait().unwrap().is_none();
                std::fs::remove_file(&birth).unwrap();
                let legacy_refused = jobs.kill_if_running("recovered").is_err();
                let legacy_untouched = child.try_wait().unwrap().is_none();
                let _ = child.kill();
                child.wait().unwrap();
                assert!(refused && untouched && legacy_refused && legacy_untouched);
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
    let remaining = || {
        identities
            .iter()
            .filter_map(|&(pid, start)| {
                inspect_process(pid)
                    .unwrap()
                    .is_some_and(|info| info.start_token == start)
                    .then_some(pid)
            })
            .collect::<Vec<_>>()
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    while !remaining().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let survivors = remaining();
    let deadline = Instant::now() + Duration::from_secs(65);
    let remains = || !remaining().is_empty();
    while remains() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!remains(), "cleanup_pending: finite job workers remained");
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
