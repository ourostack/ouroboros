//! In-process senses: event sources that write lines for monitors rather than start turns. The
//! one exception is an A2A peer going dark ([`peers`]), which wakes the agent by itself.

pub mod events;
pub mod peers;
