#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod acp;
mod client_server;
mod common;
mod http;
mod oauth;
#[path = "../../../test-support/patience.rs"]
mod patience;
mod stdio;
