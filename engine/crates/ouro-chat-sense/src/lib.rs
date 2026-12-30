//! Helpers every chat-channel sense needs, kept out of each plugin so they cannot drift.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

pub mod chunk;
pub mod format;
pub mod reaction;
pub mod stream;
pub mod typing;
