//! Shared DRY realtime voice adapter crate (`ouro-voice-sense`).
//!
//! Depends only on `ouro-sense-sdk` (never on core, mind, arc, providers, or daemon) and closes
//! the voice reliability and security invariants by construction:
//!
//! - Deterministic floor control and calibrated barge-in `response.cancel` dispatch (weak noise
//!   never cancels replies; genuine caller speech interrupts cleanly; hangup suppresses all
//!   further speech with zero 7.5 s fallback delay).
//! - Socket-drop reconnect and bounded audio ring
//!   buffering so transient Realtime/SIP drops never kill or dead-air an active call.
//! - PSTN caller-ID trust ceiling (`Acquaintance` max; never `Friend` or `Family`).
//! - Strict path-confined, token-authenticated `handle_audio` serving.
//! - Single-use HMAC-SHA256 call admission tokens, and typed call-control dispatch
//!   (`voice_place_call`, `voice_pass`, `voice_send_dtmf`, `voice_end_call`, `response.cancel`).

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

pub mod auth;
pub mod control;
pub mod floor;
pub mod media;
pub mod reconnect;
pub mod trust;
