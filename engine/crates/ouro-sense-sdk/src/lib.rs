//! Sense Protocol v1 client SDK for first-party and third-party sense plugins.
//!
//! A plugin implements [`SenseHandler`], builds a [`SenseClient`] with a token the host issued
//! for its `sense_id`, and calls [`SenseClient::send_inbound`] for each message it receives.
//! The SDK owns authentication, reconnection, heartbeats, backpressure, replay protection and
//! the authorize-before-execute gate for consequential actions.

pub mod client;
pub mod gate;
pub mod health_publisher;
pub mod keychain;
pub mod media;
pub mod offset;
pub use ouro_core::{accept, polled};
pub mod protocol;
mod retired;
pub mod testing;
pub mod transport;
pub mod upload;
pub mod waiting;

pub use client::{ClientConfig, ClientError, ReconnectPolicy, SenseClient, SenseHandler, now_ms};
pub use health_publisher::HealthPublisher;
pub use offset::OffsetFile;
pub use ouro_core::chat_names;
pub use ouro_core::exec::OutputOnceEnded;
pub use ouro_core::panics;
pub use ouro_core::telemetry::{self, MemorySink, NullSink, TelemetrySink};
pub use ouro_core::turn::{read_local_machine_id, read_local_machine_name};
pub use protocol::*;
pub use retired::{RETIRED_DIDS, current_did, past_dids};
pub use upload::UploadTimes;

/// Generates `bytes` of OS-CSPRNG randomness encoded as lowercase hex (for nonces and tokens).
pub fn random_token_hex(bytes: usize) -> String {
    ouro_core::random_hex(&ouro_core::OsRng, bytes)
}

/// Keep the named build record in stripped binaries so the installer and daemon can verify a sense without running it.
#[macro_export]
macro_rules! sense_version_asked {
    () => {{
        std::hint::black_box(concat!(
            "\x1eouro-v2-build:",
            env!("CARGO_BIN_NAME"),
            ":",
            env!("OURO_BUILD_COMMIT"),
            "|",
            env!("OURO_BUILD_LINEAGE"),
            "\x1e"
        ));
        std::hint::black_box(concat!(
            "\x1eouro-v2-code:",
            env!("CARGO_BIN_NAME"),
            ":",
            env!("OURO_BUILD_CODE"),
            "\x1e"
        ));
        $crate::built_from(env!("OURO_BUILD_CODE"));
        $crate::version_asked(env!("CARGO_BIN_NAME"), env!("OURO_BUILD_COMMIT"))
    }};
}

/// Records which source the sense was built from, which each heartbeat carries to the daemon.
pub fn built_from(code: &'static str) {
    ouro_core::build::set_code(code);
}

/// The first thing a sense binary's `main` does: makes a panic end the process, records the
/// commit it was built from (each heartbeat carries it to the daemon) and answers `--version` /
/// `-V` with `<name> <version> (<commit>)`. `true` means it printed that and `main` should exit.
pub fn version_asked(name: &str, commit: &'static str) -> bool {
    ouro_core::panics::end_process_on_panic();
    ouro_core::build::set_commit(commit);
    let asked = std::env::args()
        .nth(1)
        .is_some_and(|a| a == "--version" || a == "-V");
    if asked {
        println!("{}", ouro_core::build::describe(name));
    }
    asked
}
