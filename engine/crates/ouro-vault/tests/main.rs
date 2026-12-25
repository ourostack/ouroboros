//! One binary for the crate's integration tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(target_os = "macos")]
mod keychain;
mod vault;
