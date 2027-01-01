//! The model's waits do not cover daemon calls or shutdown. Keep the deadline and the
//! temporary directory in the parent so even a stuck test can be stopped and cleaned up.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

// 180s: three of the tests' shared 60s waits (`patience::PATIENCE`), which the library's own tests
// can't name here; derived (#2940, #5727).
pub(super) const DEADLINE: Duration = Duration::from_secs(180);
// 5s: arimendelow 2026-12-22, allow for a 1s sample or a process exit under load; guess (#2940).
const CLEANUP: Duration = Duration::from_secs(5);
const STALL: &str = "stall-turn";
const HELD: &str = "turn-held";
const STEP: &str = "turn step: ";

pub(super) fn step(message: &str) {
    // libtest can leave the test name on stdout without a newline.
    println!("\n{STEP}{message}");
    std::io::stdout().flush().unwrap();
}

fn last_step(stdout: &str) -> Option<&str> {
    stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(STEP))
}

pub(super) fn stall_at(message: &str) -> bool {
    if !Path::new(STALL).try_exists().unwrap() {
        return false;
    }
    step(message);
    fs::File::create_new(HELD).unwrap();
    true
}

fn matches_hold(held: bool, stdout: &str, expected: &str) -> bool {
    held && last_step(stdout) == Some(expected)
}

#[test]
fn a_stall_in_shutdown_does_not_count_as_a_stall_at_the_hold() {
    let waiting = "turn step: waiting for the turn\n";
    assert!(!matches_hold(false, waiting, "waiting for the turn"));
    assert!(!matches_hold(
        true,
        "waiting for the turn\n",
        "waiting for the turn"
    ));
    let shutdown = format!("{waiting}turn step: shutting down\nwaiting for the turn\n");
    assert!(!matches_hold(true, &shutdown, "waiting for the turn"));
    assert!(matches_hold(true, &shutdown, "shutting down"));
}

pub(super) fn wait_for_exit(
    child: &mut Child,
    limit: Duration,
    shorten_after: Option<&Path>,
) -> std::io::Result<Option<ExitStatus>> {
    let mut deadline = Instant::now() + limit;
    loop {
        let status = child.try_wait()?;
        if status.is_some() || Instant::now() >= deadline {
            return Ok(status);
        }
        // Shorten only after the synthetic turn or sampler has reached its wait.
        if let Some(marker) = shorten_after
            && marker.try_exists()?
        {
            deadline = deadline.min(Instant::now() + Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn stop_and_reap(child: &mut Child) -> String {
    let kill = child.kill();
    match wait_for_exit(child, CLEANUP, None) {
        Ok(Some(status)) => format!("reaped {} ({status})", child.id()),
        result => format!(
            "could not reap {}: kill={kill:?}, wait={result:?}",
            child.id()
        ),
    }
}

#[cfg(unix)]
fn sample_turn(
    mut command: Command,
    pid: u32,
    path: &Path,
    shorten_after: Option<&Path>,
) -> String {
    let mut sample = match command
        .arg(pid.to_string())
        .args(["1", "-file"])
        .arg(path)
        .spawn()
    {
        Ok(sample) => sample,
        Err(error) => return format!("could not start sample: {error}"),
    };
    match wait_for_exit(&mut sample, CLEANUP, shorten_after) {
        Ok(Some(status)) if status.success() => fs::read_to_string(path)
            .unwrap_or_else(|error| format!("could not read sample: {error}")),
        Ok(Some(status)) => format!("sample failed: {status}"),
        result => format!(
            "sample did not finish: {result:?}; {}",
            stop_and_reap(&mut sample)
        ),
    }
}

#[cfg(unix)]
#[test]
fn a_finished_sample_includes_the_turns_call_graph() {
    let dir = tempfile::tempdir().unwrap();
    let mut sampler = Command::new("/bin/sh");
    sampler.args([
        "-c",
        r#"test "$2" = 1 && test "$3" = -file && printf 'Call graph: turn %s\n' "$1" > "$4""#,
        "sample",
    ]);
    let sample = sample_turn(sampler, 42, &dir.path().join("sample.txt"), None);
    assert_eq!(sample, "Call graph: turn 42\n");
}

#[cfg(unix)]
fn sample_timeout(pid: u32, path: &Path, synthetic: bool) -> String {
    if synthetic {
        // Keep the pipe open without writing to it. The shell blocks in its own read
        // (no descendant to orphan), and exits on EOF if the test process dies.
        let mut sampler = Command::new("/bin/sh");
        sampler
            .args(["-c", r#"echo "$$" > "$4"; read -r line"#, "sample"])
            .stdin(Stdio::piped());
        return sample_turn(sampler, pid, path, Some(path));
    }
    #[cfg(target_os = "macos")]
    {
        sample_turn(Command::new("/usr/bin/sample"), pid, path, None)
    }
    #[cfg(not(target_os = "macos"))]
    String::new()
}

pub(super) fn run(test: &str, name: &str, expected_stall: Option<&str>) {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("steps");
    let stderr = dir.path().join("stderr");
    let held = dir.path().join(HELD);
    if expected_stall.is_some() {
        fs::File::create_new(dir.path().join(STALL)).unwrap();
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", test, "--nocapture"])
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(fs::File::create(&log).unwrap())
        .stderr(fs::File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let marker = expected_stall.map(|_| held.as_path());
    let outcome = match wait_for_exit(&mut child, DEADLINE, marker) {
        Ok(Some(status)) if status.success() => {
            // libtest also succeeds if the exact filter matched no test.
            let log = fs::read_to_string(&log).unwrap();
            if let Some(expected) = expected_stall {
                format!("{name} exited instead of stalling at {expected}")
            } else if last_step(&log) == Some(format!("{name} finished").as_str()) {
                return;
            } else {
                format!("{name} did not finish")
            }
        }
        Ok(Some(status)) => format!("{name} failed: {status}"),
        Ok(None) => {
            let elapsed = started.elapsed();
            // Snapshot before sampling: the child may move on while sample runs. Do not
            // propagate a read failure until the child has been stopped and reaped.
            let reached_hold = held.try_exists();
            let progress = fs::read_to_string(&log);
            #[cfg(unix)]
            let sample_path = dir.path().join("sample.txt");
            #[cfg(unix)]
            let sample = sample_timeout(child.id(), &sample_path, expected_stall.is_some());
            #[cfg(not(unix))]
            let sample = "";
            let cleanup = stop_and_reap(&mut child);
            let progress = progress.unwrap();
            let diagnostics = format!("\n{}\n{sample}", fs::read_to_string(stderr).unwrap());
            let error =
                format!("{name} timed out after {elapsed:?}; {cleanup}\n{progress}{diagnostics}");
            let Some(expected) = expected_stall else {
                panic!("{error}");
            };
            let reached_hold = reached_hold.unwrap();
            assert!(
                matches_hold(reached_hold, &progress, expected),
                "expected a stall at {expected} (hold reached: {reached_hold})\n{error}"
            );
            assert!(
                error
                    .strip_suffix(&diagnostics)
                    .is_some_and(|report| report.ends_with(&progress)),
                "timeout omitted turn progress\n{error}"
            );
            assert!(
                cleanup.starts_with(&format!("reaped {} (", child.id())),
                "{error}"
            );
            #[cfg(unix)]
            {
                let sampler =
                    fs::read_to_string(sample_path).unwrap_or_else(|e| panic!("{e}\n{error}"));
                let pid = sampler.trim();
                assert!(
                    sample.starts_with(&format!("sample did not finish: Ok(None); reaped {pid} (")),
                    "{error}"
                );
            }
            return;
        }
        Err(error) => format!(
            "cannot wait for {name}: {error}; {}",
            stop_and_reap(&mut child)
        ),
    };
    panic!(
        "{outcome}\n{}\n{}",
        fs::read_to_string(log).unwrap(),
        fs::read_to_string(stderr).unwrap()
    );
}
