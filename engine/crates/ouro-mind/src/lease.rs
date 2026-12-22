//! Which machines may run this agent, and which one this is.
//!
//! `agent.json` lists the machines, the one it goes home to first:
//!
//! ```json
//! {"presence": {"machines": [
//!   {"machineId": "machine_1", "name": "mini", "ssh": "mini"},
//!   {"machineId": "machine_2", "name": "studio", "ssh": "studio",
//!    "cannot": {"teams": "no Teams sign-in on this machine"}}
//! ]}}
//! ```
//!
//! With machines that have an `ssh` name, the agent is replicated: one machine holds
//! the lease and runs it, the others stand by with a copy of its state. `cannot` names the senses
//! and MCP servers a machine can't serve, and any other work it can't do, each with the reason;
//! while that machine holds the lease they are off and the agent is told so.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const DEFAULT_OURO: &str = "~/.local/bin/ouro-v2";
const DEFAULT_TAKEOVER_SECONDS: u64 = 180;
const DEFAULT_HANDBACK_SECONDS: u64 = 300;

/// One machine that may run the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub id: String,
    pub name: String,
    /// How the other machines reach it over ssh.
    pub ssh: String,
    /// Its bundle folder, `~/AgentBundles/<folder>` unless set.
    pub bundle: String,
    /// Its `ouro-v2`, `~/.local/bin/ouro-v2` unless set.
    pub ouro: String,
    pub cannot: BTreeMap<String, String>,
}

/// The machines that may run the agent, home first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roster {
    pub machines: Vec<Machine>,
    /// How long the holder is silent before a standby takes over.
    pub takeover_seconds: u64,
    /// How long a machine nearer home stays in sync before it takes the agent back.
    pub handback_seconds: u64,
}

impl Roster {
    /// The roster in `<root>/agent.json`; `None` when it lists none, as for most agents.
    pub fn read(root: &Path) -> Result<Option<Self>, String> {
        let path = root.join("agent.json");
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let value: Value = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text))
            .map_err(|e| format!("{} is not JSON: {e}", path.display()))?;
        let folder = root.file_name().unwrap_or_default().to_string_lossy();
        Self::parse(&value, &folder)
    }

    /// [`Self::read`] over parsed `agent.json`, for a bundle folder named `folder`. Every word
    /// that reaches a shell must be plain, so nothing here needs quoting.
    pub fn parse(agent: &Value, folder: &str) -> Result<Option<Self>, String> {
        let presence = &agent["presence"];
        let mut machines = Vec::new();
        for m in presence["machines"].as_array().into_iter().flatten() {
            let Some(ssh) = m["ssh"].as_str() else {
                continue;
            };
            let word = |key: &str, default: String| {
                let said = m[key].as_str().map_or(default, str::to_string);
                let plain = !said.is_empty()
                    && !said.starts_with('-')
                    && said
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._-@/~".contains(c));
                if plain {
                    Ok(said)
                } else {
                    Err(format!(
                        "presence.machines `{key}` is `{said}`; use letters, digits and . _ - @ / ~"
                    ))
                }
            };
            let ssh = word("ssh", ssh.into())?;
            machines.push(Machine {
                id: word("machineId", String::new())?,
                name: word("name", ssh.clone())?,
                bundle: word("bundle", format!("~/AgentBundles/{folder}"))?,
                ouro: word("ouro", DEFAULT_OURO.into())?,
                cannot: serde_json::from_value(m["cannot"].clone()).unwrap_or_default(),
                ssh,
            });
        }
        let seconds =
            |key: &str, default| presence[key].as_u64().filter(|s| *s > 0).unwrap_or(default);
        Ok((!machines.is_empty()).then(|| Self {
            machines,
            takeover_seconds: seconds("takeoverSeconds", DEFAULT_TAKEOVER_SECONDS),
            handback_seconds: seconds("handbackSeconds", DEFAULT_HANDBACK_SECONDS),
        }))
    }

    /// Where the machine with this id or name is in the list; 0 is home.
    pub fn position(&self, id_or_name: &str) -> Option<usize> {
        self.machines
            .iter()
            .position(|m| m.id == id_or_name || m.name == id_or_name)
    }
}

/// What this machine is to a replicated agent, in `state/lease.json`. Never copied between
/// machines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Role {
    /// It holds the lease: it runs the agent and is the one writer of its state.
    pub holder: bool,
    pub machine: String,
    /// The machine that holds the lease, as last read.
    pub runs_on: String,
    pub home: String,
    /// The handover this machine last served under, so its state is not replaced on a restart.
    pub served: u64,
    /// The latest handover this machine has seen.
    pub saw: u64,
    /// When this machine's copy was last level with the holder.
    pub synced_at_ms: u64,
    /// What is in the way, when something is.
    pub problem: Option<String>,
    pub cannot: BTreeMap<String, String>,
    /// Every machine the roster has listed here, so one just taken off it can still be reached.
    pub known: Vec<Machine>,
}

impl Role {
    pub fn path(root: &Path) -> PathBuf {
        root.join("state").join("lease.json")
    }

    pub fn read(root: &Path) -> Self {
        std::fs::read_to_string(Self::path(root))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn write(&self, root: &Path) -> std::io::Result<()> {
        let path = Self::path(root);
        std::fs::create_dir_all(root.join("state"))?;
        let pending = path.with_extension("json.tmp");
        std::fs::write(&pending, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(pending, path)
    }

    /// Whether `name` (a sense, an MCP server) is off here.
    pub fn is_off(&self, name: &str) -> bool {
        self.holder && self.cannot.contains_key(name)
    }

    /// What the agent is told about where it runs; `None` when it is home and nothing is off.
    pub fn prompt(&self) -> Option<String> {
        if !self.holder || (self.machine == self.home && self.cannot.is_empty()) {
            return None;
        }
        let mut text = format!("# Where you are running\n\nYou are on {}", self.machine);
        if self.machine != self.home {
            text.push_str(&format!(
                ", standing in for {home}, with your memory copied from it. You go back to {home} by yourself once it is up and in sync",
                home = self.home
            ));
        }
        text.push('.');
        if !self.cannot.is_empty() {
            text.push_str(" You can't do these here. Say so when one is needed; don't try it or promise it:\n");
            for (what, why) in &self.cannot {
                text.push_str(&format!("\n- {what}: {why}"));
            }
        }
        Some(text)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_agent_is_replicated_once_its_machines_have_an_ssh_name() {
        let one = json!({"presence": {"machines": [
            {"machineId": "a", "name": "mini"}, {"machineId": "b", "name": "laptop"}]}});
        assert_eq!(Roster::parse(&one, "x.ouro").unwrap(), None);
        let two = json!({"presence": {"machines": [
            {"machineId": "a", "name": "mini", "ssh": "mini"},
            {"machineId": "b", "ssh": "studio", "cannot": {"teams": "no sign-in"}}]}});
        let r = Roster::parse(&two, "x.ouro").unwrap().unwrap();
        assert_eq!(r.machines[0].bundle, "~/AgentBundles/x.ouro");
        assert_eq!(r.machines[1].name, "studio");
        assert_eq!(r.machines[1].cannot["teams"], "no sign-in");
        assert_eq!((r.takeover_seconds, r.handback_seconds), (180, 300));
        assert_eq!(
            (r.position("b"), r.position("mini"), r.position("c")),
            (Some(1), Some(0), None)
        );
    }

    #[test]
    fn a_word_that_would_need_quoting_is_refused() {
        for ssh in ["a; rm -rf x", "-oProxyCommand=x", ""] {
            let v = json!({"presence": {"machines": [{"machineId": "a", "ssh": ssh}]}});
            assert!(
                Roster::parse(&v, "x.ouro").unwrap_err().contains("`ssh`"),
                "{ssh}"
            );
        }
    }

    #[test]
    fn a_stand_in_says_where_it_is_and_what_it_cannot_do() {
        let mut role = Role {
            holder: true,
            machine: "mini".into(),
            home: "mini".into(),
            ..Role::default()
        };
        assert_eq!(role.prompt(), None);
        role.machine = "studio".into();
        role.cannot.insert("teams".into(), "no sign-in".into());
        let said = role.prompt().unwrap();
        assert!(said.contains("standing in for mini") && said.contains("- teams: no sign-in"));
        assert!(role.is_off("teams") && !role.is_off("a2a"));
        role.holder = false;
        assert!(role.prompt().is_none() && !role.is_off("teams"));
    }
}
