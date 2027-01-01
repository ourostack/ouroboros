#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(unix)]
mod apart;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod foreground;
mod sandbox;
mod winfile;
