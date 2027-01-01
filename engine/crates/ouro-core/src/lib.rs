//! Layer-0 contracts for Ouroboros v2. Zero workspace dependencies.
//!
//! `Fs` and `Net` abstraction traits arrive with the crates that need them
//! (sense host, sandbox); `Clock` and `Rng` are here because the turn loop, approvals and
//! sub-agent deadlines already depend on deterministic time and entropy.

pub mod accept;
pub mod breaker;
pub mod build;
pub mod console;
pub mod effort;
pub mod exec;
pub mod friend_files;
pub mod hooks;
pub mod macos_keychain;
pub mod message;
pub mod ouro_cli;
pub mod panics;
pub mod policy;
pub mod private_files;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod process_tree;
pub mod redact;
pub mod subagent;
pub mod telemetry;
pub mod tools;
pub mod turn;
pub mod waiting;

pub use exec::*;
pub use message::*;
