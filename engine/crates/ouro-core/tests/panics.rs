//! A panic inside `catch` ends only the work it wraps; any other ends the process.

use ouro_core::panics::{catch, end_process_on_panic};
use std::process::Command;

#[test]
fn catch_returns_what_the_work_made_or_what_its_panic_said() {
    assert_eq!(catch(|| 7), Ok(7));
    assert_eq!(catch(|| panic!("plain")), Err::<(), _>("plain".into()));
    let n = 3;
    assert_eq!(catch(|| panic!("n={n}")), Err::<(), _>("n=3".into()));
}

#[test]
fn a_panic_nothing_catches_ends_the_process() {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "panics::the_process"])
        .args(["--nocapture", "--test-threads=1"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&child.stdout);
    assert!(said.contains("outlived a caught panic"), "{said}");
    assert!(!said.contains("outlived a lost thread"), "{said}");
    assert!(!child.status.success());
}

/// The process [`a_panic_nothing_catches_ends_the_process`] starts.
#[test]
#[ignore = "started by a_panic_nothing_catches_ends_the_process"]
fn the_process() {
    end_process_on_panic();
    assert!(catch(|| panic!("caught")).is_err());
    crate::agent_loop_overhaul::a_tool_that_panics_fails_its_call_and_the_one_beside_it_still_answers();
    crate::agent_loop_overhaul::a_child_that_dies_reports_interrupted_instead_of_running_forever();
    println!("outlived a caught panic");
    let _ = std::thread::spawn(|| panic!("not caught")).join();
    println!("outlived a lost thread");
}
