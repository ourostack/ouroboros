#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;
mod e2e;
mod inbound;
mod jwt;
mod outbound;
#[path = "../../../test-support/patience.rs"]
mod patience;
mod restart;
mod strangers;
mod teams_delight;
