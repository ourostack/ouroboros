//! What a panic ends: the work [`catch`] wraps, or else the process.
//!
//! A turn's panic fails that turn. Any other panic would leave the process running without the
//! thread it hit (the scheduler, a sense's connection), so each binary calls
//! [`end_process_on_panic`], and whatever keeps the process running starts it whole again.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind, set_hook, take_hook};

#[cfg(panic = "abort")]
compile_error!("a turn's panic can fail that turn alone only with panic = \"unwind\"");

thread_local! {
    static CAUGHT: Cell<bool> = const { Cell::new(false) };
}

/// Whether [`catch`] will catch a panic on this thread.
pub fn caught() -> bool {
    CAUGHT.get()
}

/// Runs `work` on this thread. If it panics, returns what the panic said.
pub fn catch<T>(work: impl FnOnce() -> T) -> Result<T, String> {
    let outer = CAUGHT.replace(true);
    let ran = catch_unwind(AssertUnwindSafe(work));
    CAUGHT.set(outer);
    ran.map_err(|said| match said.downcast::<String>() {
        Ok(said) => *said,
        Err(said) => said
            .downcast_ref::<&str>()
            .map_or_else(|| "no message".into(), ToString::to_string),
    })
}

/// Makes a panic outside [`catch`], on any thread, end the process once it has been reported.
pub fn end_process_on_panic() {
    let report = take_hook();
    set_hook(Box::new(move |info| {
        report(info);
        if !caught() {
            std::process::abort();
        }
    }));
}
