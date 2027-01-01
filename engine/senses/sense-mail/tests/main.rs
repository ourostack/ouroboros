#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(unix)]
mod ends_on_panic;
#[cfg(target_os = "linux")]
mod keychain;
mod mail;
mod mail_health;
mod policy;
mod replies;
