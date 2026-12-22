//! Sense Protocol v1 client SDK for first-party and third-party sense plugins.
//!
//! A plugin implements [`SenseHandler`], builds a [`SenseClient`] with a token the host issued
//! for its `sense_id`, and calls [`SenseClient::send_inbound`] for each message it receives.
//! The SDK owns authentication, reconnection, heartbeats, backpressure, replay protection and
//! the authorize-before-execute gate for consequential actions.

pub mod client;
pub mod gate;
pub mod health_publisher;
pub mod media;
pub mod protocol;
pub mod testing;
pub mod transport;

pub use client::{ClientConfig, ClientError, ReconnectPolicy, SenseClient, SenseHandler, now_ms};
pub use health_publisher::HealthPublisher;
pub use ouro_core::telemetry::{self, MemorySink, NullSink, TelemetrySink};
pub use ouro_core::turn::{read_local_machine_id, read_local_machine_name};
pub use protocol::*;

/// Generates `bytes` of OS-CSPRNG randomness encoded as lowercase hex (for nonces and tokens).
pub fn random_token_hex(bytes: usize) -> String {
    ouro_core::random_hex(&ouro_core::OsRng, bytes)
}

/// The first thing a sense binary's `main` does: records the commit it was built from (each
/// heartbeat carries it to the daemon) and answers `--version` / `-V` with
/// `<name> <version> (<commit>)`. `true` means it printed that and `main` should exit.
pub fn version_asked(name: &str, commit: &'static str) -> bool {
    ouro_core::build::set_commit(commit);
    let asked = std::env::args()
        .nth(1)
        .is_some_and(|a| a == "--version" || a == "-V");
    if asked {
        println!("{}", ouro_core::build::describe(name));
    }
    asked
}
