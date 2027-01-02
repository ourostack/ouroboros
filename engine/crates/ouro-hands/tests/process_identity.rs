use ouro_arc::{ArcStore, JobStatus};
use ouro_core::{ToolContext, Trust};
use ouro_hands::JobManager;
use ouro_sandbox::{Sandbox, SandboxSpec, inspect_process, kill_tree, parse_ps};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn manager(dir: &Path) -> JobManager {
    JobManager::new(
        Arc::new(ArcStore::open_bundle(dir).unwrap()),
        Arc::new(Sandbox::detect()),
        dir.join("jobs"),
    )
}

fn fixture_sql(path: &Path, sql: &str) -> String {
    // Keep the copied parent fixture independent of new Rust dependencies or store internals.
    let result = Command::new("/usr/bin/sqlite3")
        .args(["-batch", "-bail"])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "fixture SQL failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr),
    );
    String::from_utf8(result.stdout).unwrap()
}

fn helper(dir: &Path, mode: &str, zone: &str, locale: &str) {
    let result = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "process_identity::identity_fixture",
            "--nocapture",
        ])
        .env("OURO_IDENTITY_FIXTURE", dir)
        .env("OURO_IDENTITY_MODE", mode)
        .env("TZ", zone)
        .env("LC_ALL", locale)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "fixture {mode} ({zone}, {locale}): {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr),
    );
}

struct JobProcess(u32, ouro_sandbox::ProcInfo);

impl JobProcess {
    fn new(pid: u32) -> Self {
        Self(pid, inspect_process(pid).unwrap().unwrap())
    }
}

impl Drop for JobProcess {
    fn drop(&mut self) {
        if inspect_process(self.0)
            .ok()
            .flatten()
            .is_some_and(|p| p.start_token == self.1.start_token)
        {
            kill_tree(self.0, None);
        }
    }
}

fn wait_until(ready: impl Fn() -> bool) {
    // 10 s: #4820 regression fixture, 2026-12-29; generous allowance for a hosted runner to schedule
    // a synthetic shell, not a production deadline.
    let until = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < until, "synthetic job did not become ready");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "subprocess fixture; run by process identity restart tests"]
fn identity_fixture() {
    let dir = std::env::var_os("OURO_IDENTITY_FIXTURE").unwrap();
    let dir = Path::new(&dir);
    let mode = std::env::var("OURO_IDENTITY_MODE").unwrap();
    let jobs = manager(dir);
    if mode.starts_with("save") {
        let spec = if mode.contains("seatbelt") {
            SandboxSpec::locked_down("identity").reads(dir).writes(dir)
        } else {
            SandboxSpec::unsandboxed("identity")
        };
        let id = jobs
            .start(
                &spec,
                // 60 s: #4820 fixture, 2026-12-29; bound even a failed helper's synthetic job,
                // generously beyond the few restart checks; guess.
                "printf 'started\\n' >> launches; remaining=600; while [ ! -f release ] && [ \"$remaining\" -gt 0 ]; do /bin/sleep 0.1; remaining=$((remaining - 1)); done",
                dir,
                &ToolContext {
                    bundle_id: "synthetic-identity".into(),
                    session_id: "synthetic-identity".into(),
                    trust: Trust::Family,
                    approved: false,
                    subagent_depth: 0,
                    action_key: None,
                    room_bytes: None,
                },
            )
            .unwrap();
        let job = jobs.store().get_job(&id).unwrap().unwrap();
        if mode.contains("legacy") {
            let ps = Command::new("/bin/ps")
                .args(["-o", "stat=,lstart=", "-p", &job.pid.to_string()])
                .output()
                .unwrap();
            let legacy = parse_ps(&String::from_utf8_lossy(&ps.stdout)).unwrap();
            let has_native = fixture_sql(
                jobs.store().path(),
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('jobs') WHERE name='start_unix_us')",
            );
            let native = match has_native.trim() {
                "1" => "start_unix_us=NULL, ",
                "0" => "",
                other => panic!("unexpected fixture schema result: {other}"),
            };
            fixture_sql(
                jobs.store().path(),
                &format!(
                    "UPDATE jobs SET {native}start_time_ns={}",
                    legacy.start_token & i64::MAX as u64,
                ),
            );
        }
        std::fs::write(dir.join("job-id"), id).unwrap();
        wait_until(|| {
            std::fs::read_to_string(dir.join("launches")).is_ok_and(|s| s == "started\n")
        });
        // A restart is a new process, not a second manager sharing the waiter's global state.
        std::process::exit(0);
    }
    let id = std::fs::read_to_string(dir.join("job-id")).unwrap();
    if mode == "running" {
        assert!(jobs.reconcile().unwrap().is_empty());
        assert_eq!(jobs.status(&id).unwrap().status, JobStatus::Running);
        assert_eq!(jobs.store().running_job_count().unwrap(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.join("launches")).unwrap(),
            "started\n"
        );
    } else if mode == "dead" {
        jobs.reconcile().unwrap();
        assert_eq!(jobs.status(&id).unwrap().status, JobStatus::Dead);
    } else if mode == "exited" {
        jobs.reconcile().unwrap();
        let job = jobs.status(&id).unwrap();
        assert_eq!((job.status, job.exit_code), (JobStatus::Exited, Some(0)));
    } else {
        panic!("unknown synthetic fixture mode");
    }
}

#[test]
fn time_zone_restart_keeps_one_job() {
    for mode in [
        "save",
        "save-legacy",
        "save-seatbelt",
        "save-seatbelt-legacy",
    ] {
        let dir = tempfile::tempdir().unwrap();
        helper(dir.path(), mode, "UTC", "C");
        let job = manager(dir.path()).list().unwrap().remove(0);
        let _owned = JobProcess::new(job.pid);
        helper(dir.path(), "running", "Asia/Tokyo", "fr_FR.UTF-8");
        helper(dir.path(), "running", "America/Los_Angeles", "en_US.UTF-8");
        let alias_dir = tempfile::tempdir().unwrap();
        let alias = alias_dir.path().join("bundle-alias");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        helper(&alias, "running", "Pacific/Honolulu", "C");
        assert!(inspect_process(job.pid).unwrap().is_some_and(|p| !p.zombie));
        std::fs::write(dir.path().join("release"), "").unwrap();
        wait_until(|| {
            std::fs::read_to_string(dir.path().join("jobs").join(&job.job_id).join("exit"))
                .is_ok_and(|s| s == "0")
        });
        helper(dir.path(), "exited", "Asia/Tokyo", "fr_FR.UTF-8");
    }
}

#[test]
fn legacy_job_rejects_another_process_and_missing_process() {
    let dir = tempfile::tempdir().unwrap();
    helper(dir.path(), "save-legacy", "UTC", "C");
    let jobs = manager(dir.path());
    let job = jobs.list().unwrap().remove(0);
    let _owned = JobProcess::new(job.pid);
    let mut other = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    fixture_sql(
        jobs.store().path(),
        &format!("UPDATE jobs SET pid={}", other.id()),
    );
    helper(dir.path(), "dead", "Asia/Tokyo", "fr_FR.UTF-8");
    assert!(
        other.try_wait().unwrap().is_none(),
        "unrelated process was touched"
    );
    other.kill().unwrap();
    other.wait().unwrap();

    let dir = tempfile::tempdir().unwrap();
    helper(dir.path(), "save", "UTC", "C");
    let job = manager(dir.path()).list().unwrap().remove(0);
    let owned = JobProcess::new(job.pid);
    drop(owned);
    wait_until(|| inspect_process(job.pid).unwrap().is_none_or(|p| p.zombie));
    helper(dir.path(), "dead", "Asia/Tokyo", "fr_FR.UTF-8");
}
