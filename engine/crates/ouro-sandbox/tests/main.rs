#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sandbox;
mod winfile;

#[cfg(target_os = "macos")]
mod pipe_race;
