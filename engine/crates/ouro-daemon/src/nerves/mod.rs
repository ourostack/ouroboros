//! Nerves: pain and signal, felt early. The friction queue (what keeps going wrong) and whether each
//! sense is still working for the people who use it (the health checks `ouro-v2 doctor` and
//! `ouro-v2 status` show), and how each agent-facing surface is used (the usage ledger).

pub(crate) mod costs;
pub mod experiments;
pub mod friction;
pub mod imessage_health;
pub mod opening;
pub mod plugin_health;
pub mod sense_checks;
pub mod surface_usage;
