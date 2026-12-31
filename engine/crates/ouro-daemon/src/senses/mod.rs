//! In-process senses: event sources that write lines for monitors rather than start turns. The
//! one exception is an A2A peer going dark ([`peers`]), which wakes the agent by itself. Which of
//! the agent's copies the Teams bot reaches, and whether it works, is watched here too
//! ([`teams_endpoint`]).

pub mod doctor_owners;
pub mod events;
pub mod peers;
pub mod teams_endpoint;
