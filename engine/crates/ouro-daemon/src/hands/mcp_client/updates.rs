//! Keep the serving connection until an exact replacement has answered discovery. The
//! version in agent.json is the last one that worked, including for the next daemon start.

use super::{
    Client, Connection, McpClientTools, McpEntryTransport, McpServerEntry, ServerSlot, ServerState,
    Startup, Status, parse_entries,
};
use crate::agent_json::{McpEdit, edit_mcp};
use semver::Version;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Weak};

const FRIENDS: &str = "@ouro.bot/friends";
const REGISTRY: &str = "https://registry.npmjs.org";

pub(super) fn read_config(root: &Path) -> Result<(String, Value), String> {
    let text = std::fs::read_to_string(root.join("agent.json"))
        .map_err(|e| format!("cannot read agent.json: {e}"))?;
    let config = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text))
        .map_err(|e| format!("invalid agent.json: {e}"))?;
    Ok((text, config))
}

// Only the package argument of this known invocation, never a server name, scope prefix,
// argument to another program, version range, or npm option.
fn version(entry: &McpServerEntry) -> Option<Version> {
    let McpEntryTransport::Stdio { command, args, .. } = &entry.transport else {
        return None;
    };
    let [yes, spec, ..] = args.as_slice() else {
        return None;
    };
    if command != "npx" || !matches!(yes.as_str(), "-y" | "--yes") {
        return None;
    }
    Version::parse(spec.strip_prefix(FRIENDS)?.strip_prefix('@')?).ok()
}

/// Records the owner's choice for just this entry. Neither the server nor npm runs here.
pub fn set_updates(root: &Path, server: &str, enabled: bool) -> Result<String, String> {
    let (text, config) = read_config(root)?;
    let current = parse_entries(&config)
        .0
        .iter()
        .find(|entry| entry.name == server)
        .and_then(version)
        .ok_or_else(|| {
            format!("`{server}` is not an enabled `npx -y {FRIENDS}@<exact version>` server")
        })?;
    edit_mcp(root, &text, server, McpEdit::AutoUpdate(enabled), || true)?;
    Ok(current.to_string())
}

fn mode(config: &Value, name: &str) -> &'static str {
    match config["mcpServers"][name].get("autoUpdate") {
        None => "held",
        Some(Value::Bool(false)) => "pinned",
        Some(Value::Bool(true)) if config.get("autoUpdate").is_none_or(|on| *on == true) => "auto",
        Some(Value::Bool(true)) => "paused",
        _ => "invalid",
    }
}

pub(super) struct Package {
    launch: Version,
    pending: bool,
    published: Option<Version>,
    check_error: Option<String>,
    rollback: Option<(Version, String)>,
}

impl Package {
    pub(super) fn status(
        &self,
        slot: &ServerSlot,
        status: Status,
        config: Option<&Value>,
    ) -> Value {
        let running = match &slot.state {
            ServerState::Connected { client, .. } if status == Status::Connected => {
                running(client, &self.launch)
            }
            _ => None,
        };
        let behind = running
            .as_ref()
            .zip(self.published.as_ref())
            .map(|(now, new)| new.cmp_precedence(now).is_gt());
        let choice = config.map(|root| mode(root, &slot.entry.name));
        json!({
            "name": FRIENDS,
            "mode": choice,
            "launch": self.launch.to_string(),
            "running": running.as_ref().map(Version::to_string),
            "published": self.published.as_ref().map(Version::to_string),
            "behind": behind,
            "check_error": self.check_error,
            "rollback": self.rollback.as_ref().filter(|_| choice == Some("auto")).map(|(v, why)| json!({"version": v.to_string(), "why": why})),
        })
    }
}

// Friends through alpha.58 reports a constant 0.1.0 in initialize. For that handshake the
// evidence is the exact npx invocation that connected, never the current file or latest tag.
fn running(client: &Client, launch: &Version) -> Option<Version> {
    let info = client.server_info();
    if info["name"] != "friends-mcp-server" {
        return None;
    }
    if info["version"] == "0.1.0" {
        return Some(launch.clone());
    }
    Version::parse(info["version"].as_str()?).ok()
}

pub(super) fn identify(root: &Path, slots: &mut [ServerSlot]) {
    if !slots.iter().any(|slot| version(&slot.entry).is_some()) {
        return;
    }
    let Ok((_, config)) = read_config(root) else {
        return;
    };
    let entries = parse_entries(&config).0;
    for slot in slots {
        if let Some(launch) = version(&slot.entry)
            && entries.contains(&slot.entry)
        {
            slot.package = Some(Package {
                launch,
                pending: false,
                published: None,
                check_error: None,
                rollback: None,
            });
        }
    }
}

fn published(registry: &str) -> Result<Version, String> {
    let response = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(super::DEFAULT_CONNECT_TIMEOUT)
        .build()
        .get(&format!("{registry}/@ouro.bot%2ffriends/latest"))
        .call()
        .map_err(|_| "could not reach the public npm registry")?;
    let invalid = "npm did not return an exact Friends release";
    if response.status() != 200 {
        return Err(invalid.into());
    }
    let body = response.into_string().map_err(|_| invalid)?;
    let manifest: Value = serde_json::from_str(&body).map_err(|_| invalid)?;
    if manifest["name"] != FRIENDS || !manifest["deprecated"].is_null() {
        return Err(invalid.into());
    }
    Version::parse(manifest["version"].as_str().ok_or(invalid)?).map_err(|_| invalid.into())
}

struct Candidate {
    entry: McpServerEntry,
    previous: Weak<Client>,
    version: Version,
    spec: String,
    config: String,
}

impl ServerSlot {
    fn candidate(
        &mut self,
        latest: Option<&Result<Version, String>>,
        config: Result<(String, Value), String>,
    ) -> Option<Candidate> {
        let package = self.package.as_mut()?;
        package.pending = false;
        if let Some(result) = latest {
            package.published = result.as_ref().ok().cloned();
            package.check_error = result.as_ref().err().cloned();
        }
        let Ok((text, config)) = config else {
            package.check_error = Some("cannot read agent.json; updates held".into());
            return None;
        };
        if mode(&config, &self.entry.name) != "auto" {
            package.rollback = None;
            return None;
        }
        let next = package.published.as_ref()?;
        if package
            .rollback
            .as_ref()
            .is_some_and(|(bad, _)| bad != next)
        {
            package.rollback = None;
        }
        if !next.cmp_precedence(&package.launch).is_gt() {
            return None;
        }
        if !parse_entries(&config).0.contains(&self.entry) {
            package.check_error = Some("server settings changed; run `ouro-v2 restart`".into());
            return None;
        }
        package.pending = true;
        let ServerState::Connected { client, .. } = &self.state else {
            return None;
        };
        if client.gone().is_some() {
            return None;
        }
        if running(client, &package.launch).as_ref() != Some(&package.launch) {
            package.pending = false;
            package.check_error = Some("cannot verify the launch version; updates held".into());
            return None;
        }
        let mut entry = self.entry.clone();
        let McpEntryTransport::Stdio { args, .. } = &mut entry.transport else {
            return None;
        };
        let spec = format!("{FRIENDS}@{next}");
        args[1].clone_from(&spec);
        Some(Candidate {
            entry,
            previous: Arc::downgrade(client),
            version: next.clone(),
            spec,
            config: text,
        })
    }
}

impl McpClientTools {
    pub(crate) fn has_packages(&self) -> bool {
        self.lock_inner().slots.iter().any(|s| s.package.is_some())
    }

    pub(crate) fn update_due(&self, hourly: bool) -> bool {
        let inner = self.lock_inner();
        !inner.closed
            && inner.slots.iter().any(|slot| {
                slot.package.as_ref().is_some_and(|p| {
                    hourly || (p.pending && matches!(slot.state, ServerState::Connected { .. }))
                })
            })
    }

    pub(crate) fn check_updates(&self, hourly: bool, idle: impl Fn() -> bool) {
        self.check_registry(hourly.then_some(REGISTRY), idle);
    }

    /// Exercise the production check against a synthetic registry in CLI tests.
    #[cfg(feature = "stand-in")]
    pub fn check_updates_on_loopback(&self, port: Option<u16>, idle: impl Fn() -> bool) {
        if self.update_due(port.is_some()) {
            let url = port.map(|port| format!("http://127.0.0.1:{port}"));
            self.check_registry(url.as_deref(), idle);
        }
    }

    fn try_release(&self, entry: &McpServerEntry, next: &Version) -> Result<Connection, String> {
        let budget = Arc::new(Startup::new(self.timeout, self.call_timeout));
        let mut conn = self
            .connect_before(entry, &budget)
            .result
            .map_err(|failure| self.redactor.redact(&failure.error))?;
        if running(&conn.client, next).as_ref() != Some(next) {
            return Err("the server did not confirm the requested version".into());
        }
        // Friends doesn't implement ping. A second request catches an exit right after
        // discovery, before this process can replace a working one.
        conn.tools = conn
            .client
            .list_tools()
            .map_err(|_| "the server stopped answering tools/list")?;
        Ok(conn)
    }

    fn check_registry(&self, url: Option<&str>, idle: impl Fn() -> bool) {
        let Ok(_checking) = self.update_lock.try_lock() else {
            return;
        };
        let latest = url.map(published);
        let indices: Vec<_> = self
            .lock_inner()
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                s.package
                    .as_ref()
                    .filter(|p| latest.is_some() || p.pending)
                    .map(|_| i)
            })
            .collect();
        for idx in indices {
            let config = read_config(&self.bundle_root);
            let candidate = {
                let mut inner = self.lock_inner();
                if inner.closed {
                    return;
                }
                inner.slots[idx].candidate(latest.as_ref(), config)
            };
            let Some(candidate) = candidate else { continue };
            if !idle() {
                continue;
            }
            let next = candidate.version;
            let trial = self.try_release(&candidate.entry, &next);
            let still_idle = idle();
            let mut inner = self.lock_inner();
            if inner.closed {
                return;
            }
            let slot = &mut inner.slots[idx];
            let ServerState::Connected { client, .. } = &slot.state else {
                continue;
            };
            // A restart or a call may have won the race during discovery. Never take a
            // live call's connection away or replace a different generation.
            if !candidate.previous.ptr_eq(&Arc::downgrade(client)) || client.gone().is_some() {
                continue;
            }
            let Some(package) = &mut slot.package else {
                continue;
            };
            package.pending = false;
            let conn = match trial {
                Err(why) => {
                    package.rollback = Some((next, why));
                    continue;
                }
                Ok(conn) => conn,
            };
            if slot
                .tools
                .iter()
                .any(|old| !conn.tools.iter().any(|new| new.name == old.name))
            {
                package.rollback = Some((
                    next,
                    "the new server no longer lists all the working tools".into(),
                ));
                drop(inner);
                continue;
            }
            if conn.client.gone().is_some() {
                package.rollback = Some((next, "the new server exited during discovery".into()));
                drop(inner);
                continue;
            }
            if !still_idle || Arc::strong_count(client) != 1 {
                package.pending = true;
                drop(inner);
                continue;
            }
            if let Err(e) = edit_mcp(
                &self.bundle_root,
                &candidate.config,
                &candidate.entry.name,
                McpEdit::Package(&candidate.spec),
                || conn.client.gone().is_none(),
            ) {
                package.rollback = Some((next, self.redactor.redact(&e)));
                drop(inner);
                continue;
            }
            package.rollback = None;
            package.launch = next;
            slot.entry = candidate.entry;
            slot.tools = conn.tools;
            let retired = std::mem::replace(
                &mut slot.state,
                ServerState::Connected {
                    client: conn.client,
                    stdio: conn.stdio,
                },
            );
            inner.rebuild_routes();
            drop(inner);
            drop(retired);
        }
    }
}
