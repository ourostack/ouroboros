#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../../../test-support/patience.rs"]
mod patience;
#[cfg(windows)]
mod windows_vault_auth;

mod acp_workspace;
mod ax_conformance;
mod backup_cli;
mod cancel_cli;
mod chat_repl_streaming;
#[cfg(unix)]
mod chat_status;
mod cli;
mod closed_pipes;
mod control_plane;
mod daemon_chat_streaming;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod doctor_database_lock;
mod doctor_fix;
mod doctor_fleet;
mod doctor_self_healing;
#[cfg(unix)]
mod ends_on_panic;
#[cfg(target_os = "linux")]
mod git_cli;
mod hatch;
mod mcp_cli;
mod memory_cli;
mod no_roster;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod process_files;
mod relative_bundle;
mod run_turn_waits;
mod slow_daemon;
mod stop_ends_commands;
mod time_turns;
mod two_machines;
mod up_after_down;
#[cfg(unix)]
mod up_with_a_locked_database;
#[cfg(windows)]
mod windows_daemon_record;
#[cfg(windows)]
mod windows_down;
#[cfg(target_os = "linux")]
mod zz_probe;
