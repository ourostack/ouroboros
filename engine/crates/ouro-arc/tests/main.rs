#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod capabilities;
mod common;
mod fts;
mod migration;
mod online_backup;
#[path = "../../../test-support/patience.rs"]
mod patience;
mod receipts;
#[cfg(unix)]
mod retention;
mod runtime;
mod search_pile;
mod store;
