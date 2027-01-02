#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod agent_loop_overhaul;
mod core_behavior;
mod friend_files;
mod helper_output;
mod measure;
mod panics;
#[path = "../../../test-support/patience.rs"]
mod patience;
mod patience_itself;
mod waiting;
