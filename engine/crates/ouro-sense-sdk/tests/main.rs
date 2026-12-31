#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod client;
mod media;

#[cfg(target_os = "linux")]
#[path = "../../../test-support/paused_process.rs"]
mod paused_process;
#[cfg(target_os = "linux")]
mod polled;
#[cfg(unix)]
mod two_daemons;
