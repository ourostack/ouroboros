//! Keep the serving connection until an exact replacement has answered discovery. The
//! version in agent.json is the last one that worked, including for the next daemon start.

use super::{
    Client, Connection, McpClientTools, McpEntryTransport, McpServerEntry, Server, ServerSlot,
    ServerState, Startup, Status, parse_entries,
};
use crate::agent_json::{McpEdit, edit_mcp};
use crate::heart::copies::Turn;
use semver::{Version, VersionReq};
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

/// The entry without the exact Friends version it launches, or `None` when it launches none.
fn unversioned(entry: &McpServerEntry) -> Option<McpServerEntry> {
    version(entry)?;
    let mut entry = entry.clone();
    if let McpEntryTransport::Stdio { args, .. } = &mut entry.transport {
        args[1] = FRIENDS.into();
    }
    Some(entry)
}

/// Whether two entries differ in nothing but the exact Friends version they launch.
fn same_launch(ours: &McpServerEntry, theirs: &McpServerEntry) -> bool {
    unversioned(ours).is_some_and(|ours| unversioned(theirs) == Some(ours))
}

/// A digest of the settings that make a server the one an approval was given for.
pub(super) fn binding(entry: &McpServerEntry) -> String {
    let settings = match unversioned(entry) {
        Some(any_version) => format!("{any_version:?}"),
        None => format!("{entry:?}"),
    };
    crate::sha256_hex(settings.as_bytes())
}

/// Why this build can't take a release that names the Ouro it needs in `engines["ouro-v2"]`,
/// as one that writes its records in a new form does.
fn needs_newer_ouro(next: &Version, needs: Option<&str>, ouro: &str) -> Option<String> {
    let needs = needs?;
    let here = Version::parse(ouro.trim_start_matches("v2-")).ok();
    let met = VersionReq::parse(needs)
        .ok()
        .zip(here)
        .is_some_and(|(needs, here)| needs.matches(&here));
    (!met).then(|| format!("{next} needs ouro-v2 {needs} and this is {ouro}, so update Ouro first"))
}

/// Whether the move from `now` to `next` crosses alpha.60, which moves the records into files that
/// an older Friends on another machine can't read (#3850).
fn splits_records(now: &Version, next: &Version) -> bool {
    Version::parse("0.1.0-alpha.60").is_ok_and(|new_form| {
        now.cmp_precedence(&new_form).is_lt() && next.cmp_precedence(&new_form).is_ge()
    })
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
    // Unmarked follows the agent's own setting, which is on by default: an exact version is the
    // only launch Ouro manages, so it can't also be the sign of a deliberate pin (#3850).
    match config["mcpServers"][name].get("autoUpdate") {
        Some(Value::Bool(false)) => "pinned",
        None | Some(Value::Bool(true)) if config.get("autoUpdate").is_none_or(|on| *on == true) => {
            "auto"
        }
        None | Some(Value::Bool(true)) => "paused",
        _ => "invalid",
    }
}

pub(super) struct Package {
    launch: Version,
    pending: bool,
    published: Option<Version>,
    /// The Ouro that release asks for, if it names one.
    needs: Option<String>,
    /// The check before the last one already found this release, so another machine that was to
    /// take it first has had its hour.
    overdue: bool,
    check_error: Option<String>,
    /// Why an update that is on waits, for more than a quiet moment.
    held: Option<String>,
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
        // A server that isn't up is as far behind as what it would launch.
        let now = if status == Status::Connected {
            running.as_ref()
        } else {
            Some(&self.launch)
        };
        let behind = now
            .zip(self.published.as_ref())
            .map(|(now, new)| new.cmp_precedence(now).is_gt());
        let choice = config.map(|root| mode(root, &slot.server.entry.name));
        json!({
            "name": FRIENDS,
            "mode": choice,
            "launch": self.launch.to_string(),
            "running": running.as_ref().map(Version::to_string),
            "published": self.published.as_ref().map(Version::to_string),
            "behind": behind,
            "check_error": self.check_error.as_ref().or(self.held.as_ref().filter(|_| choice == Some("auto"))),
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
    if !slots
        .iter()
        .any(|slot| version(&slot.server.entry).is_some())
    {
        return;
    }
    let Ok((_, config)) = read_config(root) else {
        return;
    };
    let entries = parse_entries(&config).0;
    for slot in slots {
        if slot.package.is_none()
            && let Some(launch) = version(&slot.server.entry)
            && entries.contains(&slot.server.entry)
        {
            slot.package = Some(Package {
                launch,
                pending: false,
                published: None,
                needs: None,
                overdue: false,
                check_error: None,
                held: None,
                rollback: None,
            });
        }
    }
}

struct Release {
    version: Version,
    needs: Option<String>,
}

fn published(registry: &str) -> Result<Release, String> {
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
    let version = Version::parse(manifest["version"].as_str().ok_or(invalid)?)
        .map_err(|_| invalid.to_string())?;
    let needs = manifest["engines"]["ouro-v2"].as_str().map(String::from);
    Ok(Release { version, needs })
}

struct Candidate {
    entry: McpServerEntry,
    /// The connection this replaces; none for a server that is down.
    previous: Option<Weak<Client>>,
    version: Version,
    spec: String,
    config: String,
}

impl ServerSlot {
    /// Whether this server stays although `entry` names another version of it. While it updates
    /// by itself, a newer version saved in agent.json is tried beside it first, unless it isn't
    /// running. `entry` can also be from before an update that has since saved its own version.
    pub(super) fn follows(&mut self, entry: &McpServerEntry, config: &Value) -> bool {
        let ours = &self.server.entry;
        let Some(package) = &mut self.package else {
            return false;
        };
        if !same_launch(ours, entry) || mode(config, &ours.name) != "auto" {
            return false;
        }
        let entries = parse_entries(config).0;
        let saved = entries.iter().find(|e| same_launch(ours, e));
        let Some(ahead) = saved
            .and_then(version)
            .map(|saved| saved.cmp_precedence(&package.launch))
        else {
            return false;
        };
        package.pending |= ahead.is_gt();
        let running = match &self.state {
            ServerState::Connected { client, .. } => client.gone().is_none(),
            ServerState::Starting(_) => true,
            ServerState::Pending | ServerState::Down => false,
        };
        ahead.is_eq() || ahead.is_gt() && running
    }

    fn candidate(
        &mut self,
        latest: Option<&Result<Release, String>>,
        config: Result<(String, Value), String>,
        turn: Turn,
    ) -> Option<Candidate> {
        let package = self.package.as_mut()?;
        package.pending = false;
        package.held = None;
        if let Some(result) = latest {
            let release = result.as_ref().ok();
            let version = release.map(|r| r.version.clone());
            package.overdue = version.is_some() && version == package.published;
            package.published = version;
            package.needs = release.and_then(|r| r.needs.clone());
            package.check_error = result.as_ref().err().cloned();
        }
        let Ok((text, config)) = config else {
            package.check_error = Some("cannot read agent.json; updates held".into());
            return None;
        };
        if mode(&config, &self.server.entry.name) != "auto" {
            package.rollback = None;
            return None;
        }
        let newest = package.published.as_ref()?;
        let failed = package.rollback.as_ref().map(|(bad, _)| bad.clone());
        if package
            .rollback
            .as_ref()
            .is_some_and(|(bad, _)| bad != newest)
        {
            package.rollback = None;
        }
        let ahead = newest.cmp_precedence(&package.launch);
        // Also said of a release that already runs: another machine's newer Ouro may have saved it.
        if ahead.is_ge()
            && let Some(why) =
                needs_newer_ouro(newest, package.needs.as_deref(), ouro_core::build::VERSION)
        {
            package.held = Some(why);
            return None;
        }
        if !ahead.is_gt() {
            return None;
        }
        let entries = parse_entries(&config).0;
        let ours = entries.iter().find(|e| same_launch(&self.server.entry, e));
        let Some(saved) = ours.and_then(version) else {
            package.held = Some("server settings changed; the next turn uses them".into());
            return None;
        };
        // Another machine that shares this bundle saved a release this one hasn't looked up yet.
        if saved.cmp_precedence(newest).is_gt() {
            package.held = Some(format!(
                "agent.json names {saved}, which this machine takes once an hourly check finds it on npm"
            ));
            return None;
        }
        package.pending = true;
        // Two machines that each save their own choice leave the bundle's sync a conflict, so
        // one takes a new release and the others follow the file, or take it an hour later.
        // One that already failed here isn't followed again before the release after it.
        let moved =
            saved.cmp_precedence(&package.launch).is_gt() && failed.as_ref() != Some(&saved);
        let next = if moved && turn != Turn::Alone {
            saved
        } else if turn == Turn::Unsure {
            return None;
        } else if turn != Turn::Alone && splits_records(&package.launch, newest) {
            package.held = Some(format!(
                "{newest} keeps its records in a form that older Friends can't read, and other machines may share this bundle. Once all of them have synced, put {newest} in agent.json on each one"
            ));
            return None;
        } else if turn == Turn::Later && !package.overdue {
            package.held = Some(format!(
                "another of the agent's machines takes {newest} first; this one follows within about an hour"
            ));
            return None;
        } else {
            newest.clone()
        };
        let previous = match &self.state {
            ServerState::Connected { client, .. } if client.gone().is_none() => {
                if running(client, &package.launch).as_ref() != Some(&package.launch) {
                    package.pending = false;
                    package.held = Some("cannot verify the launch version; updates held".into());
                    return None;
                }
                Some(Arc::downgrade(client))
            }
            // The new release may be the one that starts.
            ServerState::Down if self.previous_start.strong_count() == 0 => None,
            _ => return None,
        };
        let mut entry = self.server.entry.clone();
        let McpEntryTransport::Stdio { args, .. } = &mut entry.transport else {
            return None;
        };
        let spec = format!("{FRIENDS}@{next}");
        args[1].clone_from(&spec);
        Some(Candidate {
            entry,
            previous,
            version: next,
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
                    hourly
                        || (p.pending
                            && matches!(
                                slot.state,
                                ServerState::Connected { .. } | ServerState::Down
                            ))
                })
            })
    }

    /// `turn` is where this machine stands among the agent's others in taking a new release.
    pub(crate) fn check_updates(&self, hourly: bool, turn: Turn, idle: impl Fn() -> bool) {
        self.check_registry(hourly.then_some(REGISTRY), turn, idle);
    }

    /// Exercise the production check against a synthetic registry in CLI tests.
    #[cfg(feature = "stand-in")]
    pub fn check_updates_on_loopback(
        &self,
        port: Option<u16>,
        turn: Turn,
        idle: impl Fn() -> bool,
    ) {
        if self.update_due(port.is_some()) {
            let url = port.map(|port| format!("http://127.0.0.1:{port}"));
            self.check_registry(url.as_deref(), turn, idle);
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

    fn check_registry(&self, url: Option<&str>, turn: Turn, idle: impl Fn() -> bool) {
        let Ok(_checking) = self.update_lock.try_lock() else {
            return;
        };
        let latest = url.map(published);
        let servers: Vec<_> = self
            .lock_inner()
            .slots
            .iter()
            .filter(|s| {
                s.package
                    .as_ref()
                    .is_some_and(|p| latest.is_some() || p.pending)
            })
            .map(|s| Arc::clone(&s.server))
            .collect();
        for server in servers {
            let Ok(restarting) = server.restart.try_lock() else {
                continue;
            };
            let config = read_config(&self.bundle_root);
            let candidate = {
                let mut inner = self.lock_inner();
                if inner.closed {
                    return;
                }
                // An edit may remove or replace the server at any point before the swap.
                inner
                    .slot(&server)
                    .and_then(|slot| slot.candidate(latest.as_ref(), config, turn))
            };
            let Some(candidate) = candidate else { continue };
            // A call to a server that is down waits for the new release's answer. One to a server
            // that is up never waits for the trial.
            let _restarting = candidate.previous.is_none().then_some(restarting);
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
            let Some(slot) = inner.slot(&server) else {
                drop(inner);
                continue;
            };
            // A restart or a call may have won the race during discovery. Never take a
            // live call's connection away or replace a different generation.
            let in_use = match (&slot.state, &candidate.previous) {
                (ServerState::Connected { client, .. }, Some(previous))
                    if previous.ptr_eq(&Arc::downgrade(client)) && client.gone().is_none() =>
                {
                    Arc::strong_count(client) != 1
                }
                (ServerState::Down, None) => false,
                _ => continue,
            };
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
            if !still_idle || in_use {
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
            slot.server = Arc::new(Server {
                entry: candidate.entry,
                binding: server.binding.clone(),
                restart: Arc::clone(&server.restart),
            });
            slot.tools = conn.tools;
            slot.boot_failures = 0;
            slot.boot_retry_at = None;
            slot.stderr_file = self.keep_stderr(&slot.server.entry.name, None);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_waits_for_the_ouro_it_needs() {
        let next = Version::parse("0.1.0-alpha.61").unwrap();
        let why = |needs, ouro| needs_newer_ouro(&next, needs, ouro);
        assert_eq!(why(None, "v2-2.0.0"), None);
        assert_eq!(why(Some(">=2.0.0"), "v2-2.0.1"), None);
        assert_eq!(
            why(Some(">=2.1.0"), "v2-2.0.1").unwrap(),
            "0.1.0-alpha.61 needs ouro-v2 >=2.1.0 and this is v2-2.0.1, so update Ouro first"
        );
        // Neither a build whose number can't be compared nor a rule we can't read counts as met.
        assert!(why(Some(">=2.0.0"), "v2-alpha.110").is_some());
        assert!(why(Some("soon"), "v2-2.0.0").is_some());
    }

    #[test]
    fn only_a_deliberate_pin_or_the_agents_own_setting_stops_updates() {
        let of = |config: Value| mode(&config, "friends");
        assert_eq!(of(json!({"mcpServers":{"friends":{}}})), "auto");
        assert_eq!(
            of(json!({"mcpServers":{"friends":{"autoUpdate":false}}})),
            "pinned"
        );
        assert_eq!(
            of(json!({"autoUpdate":false,"mcpServers":{"friends":{}}})),
            "paused"
        );
        assert_eq!(
            of(json!({"mcpServers":{"friends":{"autoUpdate":"no"}}})),
            "invalid"
        );
    }

    #[test]
    #[cfg(unix)]
    fn an_update_and_an_edit_of_the_version_share_one_server() {
        use crate::credentials::CredentialManager;
        use ouro_core::redact::SecretRedactor;
        use ouro_core::telemetry::MemorySink;
        use ouro_core::{ToolCall, ToolContext, ToolExecutor, Trust};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let npx = root.join("npx");
        // `release` answers with the version that serves the call.
        std::fs::write(
            &npx,
            r#"#!/usr/bin/python3 -ISB
import json, sys
version = sys.argv[2].split('@')[-1]
if 'broken' in version: sys.exit(3)
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req: continue
    result = {
        'initialize': {'protocolVersion': '2024-11-05', 'capabilities': {'tools': {}},
            'serverInfo': {'name': 'friends-mcp-server', 'version': version}},
        'tools/list': {'tools': [{'name': 'release', 'inputSchema': {'type': 'object'}}]},
        'tools/call': {'content': [{'type': 'text', 'text': version}]},
    }[req['method']]
    print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': result}), flush=True)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&npx, std::fs::Permissions::from_mode(0o700)).unwrap();
        let save = |version: &str, updates: bool| {
            let config = json!({"name": "ada", "mcpServers": {"friends": {"command": "npx",
                "args": ["-y", format!("{FRIENDS}@{version}")], "env": {"PATH": root},
                "autoUpdate": updates}}});
            std::fs::write(root.join("agent.json"), config.to_string()).unwrap();
            super::super::load_bundle_mcp_entries(root).0
        };
        let log = Arc::new(MemorySink::default());
        let errors = || {
            let events = log.events();
            events
                .iter()
                .filter(|e| e.name == "mcp_server_error")
                .count()
        };
        let open = || {
            let redactor = Arc::new(SecretRedactor::new());
            let credentials = Arc::new(CredentialManager::new("ada", Arc::clone(&redactor)));
            let tools = McpClientTools::from_bundle(root, credentials, redactor);
            Arc::new(tools.with_startup_log(log.clone()))
        };
        let release = |tools: &dyn ToolExecutor| {
            let call = ToolCall {
                id: "1".into(),
                name: "mcp__friends__release".into(),
                input: json!({}),
            };
            let ctx = ToolContext {
                bundle_id: String::new(),
                session_id: String::new(),
                trust: Trust::Family,
                approved: false,
                subagent_depth: 0,
                action_key: None,
            };
            tools.execute(&call, &ctx).content
        };
        let bound = |tools: &Arc<McpClientTools>| {
            let binding = tools.for_turn().descriptors()[0].binding.clone();
            assert!(binding.is_some());
            binding
        };
        let publish = |tools: &McpClientTools, version: &str| {
            let mut inner = tools.lock_inner();
            inner.slots[0].package.as_mut().unwrap().published = Version::parse(version).ok();
        };

        // A turn, and an approval, carry on with their server after an update of it.
        let old = save("1.0.0", true);
        let tools = open();
        let turn = tools.for_turn();
        let approved = bound(&tools);
        assert_eq!(release(&*turn), "1.0.0");
        publish(&tools, "1.1.0");
        tools.check_registry(None, Turn::Alone, || true);
        assert_eq!(release(&*turn), "1.0.0", "nothing asked for an update");
        tools.lock_inner().slots[0]
            .package
            .as_mut()
            .unwrap()
            .pending = true;
        tools.check_registry(None, Turn::Alone, || true);
        assert_eq!(release(&*turn), "1.1.0");
        assert_eq!(bound(&tools), approved);
        assert_eq!(bound(&open()), approved, "after a restart too");

        // A turn that read agent.json just before the update doesn't bring the old one back.
        let pid = || tools.status_snapshot()["servers"][0]["pid"].clone();
        let running = pid();
        tools.reconcile(old, Vec::new());
        assert_eq!(release(&*tools.for_turn()), "1.1.0");

        // A newer version in the file is tried beside the working one, once nothing runs.
        tools.reconcile(save("1.2.0", true), Vec::new());
        assert_eq!(release(&*tools.for_turn()), "1.1.0");
        assert_eq!(pid(), running);
        assert!(tools.update_due(false));
        publish(&tools, "1.2.0");
        tools.check_registry(None, Turn::Alone, || true);
        assert_eq!(release(&*tools.for_turn()), "1.2.0");

        // An older one, or any while updates are off for it, is an edit like any other.
        tools.reconcile(save("1.1.0", true), Vec::new());
        assert_eq!(release(&*tools.for_turn()), "1.1.0");
        tools.reconcile(save("1.2.0", false), Vec::new());
        assert_eq!(release(&*tools.for_turn()), "1.2.0");
        assert!(tools.lock_inner().slots[0].package.is_some());
        assert!(release(&*turn).contains("removed or reconfigured"));

        // With nothing running to keep, a newer one that fixes it is used at once too.
        tools.reconcile(save("1.3.0-broken", false), Vec::new());
        assert!(tools.for_turn().descriptors().is_empty());
        tools.reconcile(save("1.3.0", true), Vec::new());
        assert_eq!(release(&*tools.for_turn()), "1.3.0");

        // A release that won't start leaves the working one, and the log says why.
        let before = errors();
        publish(&tools, "1.4.0-broken");
        tools.lock_inner().slots[0]
            .package
            .as_mut()
            .unwrap()
            .pending = true;
        tools.check_registry(None, Turn::Alone, || true);
        assert_eq!(release(&*tools.for_turn()), "1.3.0");
        assert_eq!(errors(), before + 1);

        // Pausing every update uses a version that was waiting to be tried.
        let daemon = crate::Daemon::open(root).unwrap();
        let answers = || release(&*daemon.mcp_tools().for_turn());
        assert_eq!(answers(), "1.3.0");
        save("1.4.0", true);
        daemon.refresh_bundle();
        assert_eq!(answers(), "1.3.0");
        let path = root.join("agent.json");
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["autoUpdate"] = json!(false);
        std::fs::write(path, config.to_string()).unwrap();
        daemon.refresh_bundle();
        assert_eq!(answers(), "1.4.0");
    }
}
