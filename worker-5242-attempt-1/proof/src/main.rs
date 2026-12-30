use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn command(program: &str, args: &[&str]) -> Result<String, String> {
    println!("PROOF command: {program} {}", args.join(" "));
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("{program}: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    print!("{stdout}");
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    if output.status.success() {
        Ok(stdout)
    } else {
        Err(format!("{program} exited with {}", output.status))
    }
}

fn check_retry(stdout: &str) -> Result<(), String> {
    let mut summaries = stdout
        .lines()
        .filter(|line| line.starts_with("test result:"));
    if summaries.next().is_some_and(|line| {
        line.starts_with("test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; ")
    }) && summaries.next().is_none()
    {
        Ok(())
    } else {
        Err("the original retry test did not execute exactly once successfully".into())
    }
}

fn check_source(engine: &Path, head: &str) -> Result<(), String> {
    let actual = Command::new("git")
        .current_dir(engine)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|error| error.to_string())?;
    if !actual.status.success() || String::from_utf8_lossy(&actual.stdout).trim() != head {
        return Err("checkout does not match the requested source commit".into());
    }
    let indexed = Command::new("git")
        .current_dir(engine)
        .args(["ls-files", "-v", "-f", "-z", "--", "."])
        .output()
        .map_err(|error| error.to_string())?;
    // This proof uses a fresh Actions checkout: index shortcuts must not hide product edits.
    if !indexed.status.success()
        || indexed
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .any(|entry| entry.first() != Some(&b'H'))
    {
        return Err("engine index flags prevent verification of the source content".into());
    }
    let changed = Command::new("git")
        .current_dir(engine)
        .args(["status", "--porcelain", "--untracked-files=all", "--", "."])
        .output()
        .map_err(|error| error.to_string())?;
    if !changed.status.success() || !changed.stdout.is_empty() {
        return Err(format!(
            "engine content differs from the requested source commit: {}{}",
            String::from_utf8_lossy(&changed.stdout),
            String::from_utf8_lossy(&changed.stderr)
        ));
    }
    Ok(())
}

fn tests() -> Result<(), String> {
    println!("PROOF focused minder suite");
    command(
        "cargo",
        &[
            "test",
            "--locked",
            "-p",
            "ouro-cli",
            "--lib",
            "minder::tests",
        ],
    )?;
    for pass in 1..=3 {
        println!("PROOF full library pass {pass}/3");
        command(
            "cargo",
            &[
                "test",
                "--locked",
                "-p",
                "ouro-cli",
                "--lib",
                "--",
                "--test-threads=16",
            ],
        )?;
        println!("PROOF full library pass {pass}/3 PASSED");
    }
    for pass in 1..=20 {
        let output = command(
            "cargo",
            &[
                "test",
                "--locked",
                "-p",
                "ouro-cli",
                "--lib",
                "minder::tests::a_service_reset_before_a_failed_start_is_tried_again",
                "--",
                "--exact",
            ],
        )?;
        check_retry(&output)?;
        println!("PROOF refused-start pass {pass}/20 PASSED");
    }
    Ok(())
}

fn proof() -> Result<(), String> {
    let head = std::env::args().nth(1).ok_or("expected source commit")?;
    command("cargo", &["test", "--locked"])?;
    std::env::set_current_dir("../../engine").map_err(|error| error.to_string())?;
    command("git", &["fetch", "--no-tags", "--depth=1", "origin", &head])?;
    command("git", &["checkout", "--detach", &head])?;
    check_source(Path::new("."), &head)?;
    println!("PROOF exact source head: {head}");
    command("cargo", &["fmt", "--all", "--", "--check"])?;
    command(
        "cargo",
        &[
            "clippy",
            "--locked",
            "-p",
            "ouro-cli",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
    )?;
    // Builder, 2026-12-30, #5242: two synthetic CPU workers, capped at ten minutes,
    // only on this disposable Linux runner; a bounded contention probe, not a threshold.
    if cfg!(target_os = "linux") {
        under_contention(Duration::from_secs(600), tests)?;
    } else {
        println!("PROOF functional checks without synthetic CPU contention");
        tests()?;
    }
    println!("PROOF ACCEPTED exact source head {head}");
    Ok(())
}

fn under_contention(
    duration: Duration,
    test: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(Barrier::new(3));
    let deadline = Instant::now() + duration;
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let stop = stop.clone();
            let ready = ready.clone();
            std::thread::spawn(move || {
                ready.wait();
                while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                    for number in 0_u64..100_000 {
                        std::hint::black_box(number.wrapping_mul(31));
                    }
                }
            })
        })
        .collect();
    ready.wait();
    println!("PROOF synthetic contention started: two workers");
    let result = test();
    let within_limit = Instant::now() < deadline;
    stop.store(true, Ordering::Relaxed);
    for worker in workers {
        worker.join().map_err(|_| "synthetic CPU worker panicked")?;
    }
    result?;
    if !within_limit {
        return Err("tests outlasted the bounded synthetic contention".into());
    }
    Ok(())
}

#[test]
fn missing_ignored_or_failed_retry_executions_are_not_accepted() {
    for (summary, accepted) in [
        (
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out",
            false,
        ),
        (
            "test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out",
            false,
        ),
        (
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out",
            false,
        ),
        (
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
            true,
        ),
    ] {
        assert_eq!(check_retry(summary).is_ok(), accepted, "{summary}");
    }
}

#[test]
fn a_matching_head_with_changed_product_content_is_not_accepted() {
    let root = std::env::current_dir()
        .unwrap()
        .join(format!("git-source-check-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let engine = root.join("engine");
    std::fs::create_dir(&engine).unwrap();
    let source = engine.join("product.rs");
    std::fs::write(&source, "original").unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    git(&["init", "--quiet"]);
    git(&["add", "engine"]);
    git(&[
        "-c",
        "user.name=Proof Fixture",
        "-c",
        "user.email=fixture.invalid",
        "commit",
        "--quiet",
        "-m",
        "synthetic source",
    ]);
    let head = git(&["rev-parse", "HEAD"]);
    std::fs::write(root.join("separate-probe"), "proof material").unwrap();
    check_source(&engine, head.trim()).unwrap();
    assert!(check_source(&engine, "a different source commit").is_err());
    std::fs::write(&source, "changed product").unwrap();
    git(&["checkout", "--detach", head.trim()]);
    assert!(check_source(&engine, head.trim()).is_err());
    git(&["add", "engine"]);
    assert!(check_source(&engine, head.trim()).is_err());
    std::fs::write(&source, "original").unwrap();
    git(&["add", "engine"]);
    check_source(&engine, head.trim()).unwrap();
    std::fs::rename(&source, engine.join("moved.rs")).unwrap();
    assert!(check_source(&engine, head.trim()).is_err());
    std::fs::rename(engine.join("moved.rs"), &source).unwrap();
    for (flag, undo) in [
        ("--assume-unchanged", "--no-assume-unchanged"),
        ("--skip-worktree", "--no-skip-worktree"),
    ] {
        git(&["update-index", flag, "engine/product.rs"]);
        std::fs::write(&source, "hidden product change").unwrap();
        git(&["checkout", "--detach", head.trim()]);
        assert!(check_source(&engine, head.trim()).is_err(), "{flag}");
        git(&["update-index", undo, "engine/product.rs"]);
        std::fs::write(&source, "original").unwrap();
        check_source(&engine, head.trim()).unwrap();
    }
    std::fs::write(engine.join("untracked.rs"), "unpublished product").unwrap();
    assert!(check_source(&engine, head.trim()).is_err());
}

#[test]
fn successful_tests_after_contention_expires_are_not_accepted() {
    let result = under_contention(Duration::ZERO, || Ok(()));
    assert_eq!(
        result.unwrap_err(),
        "tests outlasted the bounded synthetic contention"
    );
}

#[test]
fn test_failures_are_preserved_after_contention_stops() {
    let result = under_contention(Duration::ZERO, || Err("test failed".into()));
    assert_eq!(result.unwrap_err(), "test failed");
}

fn main() {
    if let Err(error) = proof() {
        eprintln!("PROOF FAILED: {error}");
        std::process::exit(1);
    }
}
