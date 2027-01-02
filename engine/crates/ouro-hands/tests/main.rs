#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod discovery;
mod family_reach;
#[cfg(unix)]
mod live_database;
#[path = "../../../test-support/patience.rs"]
mod patience;
mod plugins;
#[cfg(unix)]
mod private_files;
#[cfg(target_os = "macos")]
mod process_identity;
mod shell_results;
mod skills_tools;
mod tool_ergonomics;
#[cfg(unix)]
mod tool_file_modes;
mod tools;
