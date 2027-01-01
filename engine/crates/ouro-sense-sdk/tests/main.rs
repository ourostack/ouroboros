#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod client;
mod media;

#[path = "../../../test-support/patience.rs"]
mod patience;
const _: () = assert!(
    ouro_sense_sdk::testing::PATIENCE.as_secs() == patience::PATIENCE.as_secs(),
    "the mock host waits as long as every other test"
);

#[cfg(target_os = "linux")]
#[path = "../../../test-support/paused_process.rs"]
mod paused_process;
#[cfg(target_os = "linux")]
mod polled;
