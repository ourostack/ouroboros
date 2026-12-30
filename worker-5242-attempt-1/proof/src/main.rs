use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn command(program: &str, args: &[&str]) -> Result<(), String> {
    println!("PROOF command: {program} {}", args.join(" "));
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|error| format!("{program}: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {status}"))
    }
}

fn tests() -> Result<(), String> {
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
        command(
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
    let actual = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|error| error.to_string())?;
    if !actual.status.success() || String::from_utf8_lossy(&actual.stdout).trim() != head {
        return Err("checkout does not match the requested source commit".into());
    }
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
    under_contention(Duration::from_secs(600), tests)?;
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
