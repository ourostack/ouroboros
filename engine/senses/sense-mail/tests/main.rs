#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(unix)]
mod ends_on_panic;
mod mail;
mod mail_health;
mod policy;
mod replies;
