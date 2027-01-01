//! How a Rust test waits for something that should happen. Each test crate includes this file with
//! `#[path]`, and uses the function that fits.

// No crate needs all of these.
#![allow(dead_code)]

use std::time::{Duration, Instant};

/// How long to keep looking. A wait ends as soon as it sees what it waits for, so this costs a
/// passing test nothing.
///
/// A timer in the code under test that could also end the wait has to be much longer than this, or
/// the test passes with the code broken.
///
/// 60 s: Claude 12-31, ouroboros#5727. Healthy turns stood still for up to 6 s on Windows, measured
/// (#5098), and 10 s ran out in the merge queue (#5746); ten times the first is judgment.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// Waits until `done`, and fails the test at the caller's line if it never is.
#[track_caller]
pub fn until(what: &str, mut done: impl FnMut() -> bool) {
    until_some(what, || done().then_some(()));
}

/// Waits until `look` finds something, and returns it.
#[track_caller]
pub fn until_some<T>(what: &str, look: impl FnMut() -> Option<T>) -> T {
    match look_for(PATIENCE, look) {
        Some(found) => found,
        None => panic!("never happened in {PATIENCE:?}: {what}"),
    }
}

/// Whether `done` comes true, for `assert!(eventually(|| ...), "{details}")`.
pub fn eventually(mut done: impl FnMut() -> bool) -> bool {
    look_for(PATIENCE, || done().then_some(())).is_some()
}

/// Looks until `limit` has passed, then once more: a stalled machine can use up the whole limit
/// between two looks.
pub fn look_for<T>(limit: Duration, mut look: impl FnMut() -> Option<T>) -> Option<T> {
    let give_up = Instant::now() + limit;
    loop {
        let last = Instant::now() >= give_up;
        let found = look();
        if found.is_some() || last {
            return found;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
