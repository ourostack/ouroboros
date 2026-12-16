//! The core sense host: the universal invariants every sense obeys, first-party or not.
//!
//! * [`config`]/[`auth`]/[`identity`]: the host, never the plugin, decides who may connect,
//!   which transports a plugin may speak for, and each transport's trust ceiling. A sender's
//!   effective trust is `min(friend trust, transport ceiling)`.
//! * [`link`]: the host side of Sense Protocol v1 (authenticated handshake, replay-protected
//!   host frames, typed call control).
//! * [`host`]: one turn pipeline for every sense, durable inbound and turn-attempt journals,
//!   per-conversation serialization, `attempted` side-effect journaling before every outbound
//!   write and stop-and-reconcile recovery.
//! * [`notice`]/[`control`]: the deterministic outbound notice router and the non-LLM
//!   pause/resume interception that works while the provider is down.
//! * [`media`]/[`compose`]: mobile-safe attachment validation and the Composed UI fallback.
//! * [`steer`]: live steering of a running turn, barge-in, and the active-turn status snapshot.
//! * [`outage_replay`]: replaying a turn the model could not answer once a backoff wait is
//!   over, while its sense stays connected.
//! * [`presence`]: a person who writes while a turn is deep in long work hears back within
//!   seconds, and the typing indicator stays on while the turn runs.

pub mod auth;
pub mod compose;
pub mod config;
pub mod control;
pub mod friends;
pub mod host;
pub mod identity;
pub mod link;
pub mod media;
pub mod notice;
pub mod outage_replay;
pub mod presence;
pub mod runner;
pub mod steer;
pub mod transcribe;
