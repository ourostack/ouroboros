//! Optional computer-use bridge (`hackamore`).
//!
//! Hackamore is an *optional* Agent Plugin; nothing here is compiled against
//! hackamore code. A plugin qualifies when it is already loaded and verified
//! (see [`crate::plugins::load_pinned`]), is named [`HACKAMORE_PLUGIN_NAME`],
//! declares `"contract": "computer-use/1"` (under `extensions["bot.ouro.plugin"]`
//! or legacy top-level `ouro`) and declares exactly one MCP server. Absence is
//! a normal state, never an error for core.
//!
//! Every tool exposed by that server is **Consequential**: it drives the
//! user's real desktop, so hosts must ask for confirmation before each call
//! (see [`HackamoreStatus::requires_confirmation`]).

use serde_json::{Value, json};

use crate::plugins::{McpServerSpec, Plugin};

pub const HACKAMORE_PLUGIN_NAME: &str = "hackamore";
pub const HACKAMORE_CONTRACT: &str = "computer-use/1";

#[derive(Debug, Clone, PartialEq)]
pub enum HackamoreStatus {
    Absent,
    Available {
        server: McpServerSpec,
        plugin_version: String,
    },
    Invalid {
        reason: String,
    },
}

/// Find the hackamore plugin among already-verified plugins.
pub fn resolve(plugins: &[Plugin]) -> HackamoreStatus {
    let mut found = plugins.iter().filter(|p| p.name == HACKAMORE_PLUGIN_NAME);
    let Some(plugin) = found.next() else {
        return HackamoreStatus::Absent;
    };
    let invalid = |reason: String| HackamoreStatus::Invalid { reason };
    if found.next().is_some() {
        return invalid("more than one `hackamore` plugin is loaded".into());
    }
    match plugin.contract.as_deref() {
        Some(HACKAMORE_CONTRACT) => {}
        Some(other) => return invalid(format!("contract `{other}` is not `{HACKAMORE_CONTRACT}`")),
        None => return invalid(format!("plugin does not declare `{HACKAMORE_CONTRACT}`")),
    }
    match plugin.mcp_servers.as_slice() {
        [server] => HackamoreStatus::Available {
            server: server.clone(),
            plugin_version: plugin.version.clone(),
        },
        servers => invalid(format!(
            "expected exactly one MCP server, found {}",
            servers.len()
        )),
    }
}

impl HackamoreStatus {
    /// True for every tool of the hackamore server: all are Consequential.
    pub fn requires_confirmation(&self, server_name: &str) -> bool {
        matches!(self, HackamoreStatus::Available { server, .. } if server.name == server_name)
    }

    /// The bridge descriptor, only when available.
    pub fn descriptor_json(&self) -> Option<Value> {
        match self {
            HackamoreStatus::Available { server, .. } => Some(json!({
                "plugin": HACKAMORE_PLUGIN_NAME,
                "contract": HACKAMORE_CONTRACT,
                "optional": true,
                "server": server,
            })),
            _ => None,
        }
    }
}
