//! Keep the serving connection until an exact replacement has answered discovery. The
//! version in agent.json is the last one that worked, including for the next daemon start. Another
//! machine may have saved one that needs a newer Ouro than this machine has, so each machine also
//! remembers the last one that worked on it, and starts that instead ([`Servers::pick_release`]).

use super::{
    Client, Connection, McpEntryTransport, McpServerEntry, Server, ServerSlot, ServerState,
    Servers, Startup, Status, parse_entries, unless_it_panics,
};
use crate::agent_json::{McpEdit, edit_mcp};
use crate::friends_living::FRIENDS_PACKAGE as FRIENDS;
use crate::heart::copies::Turn;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{Clock, SystemClock};
use semver::{Version, VersionReq};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak, mpsc};
use std::time::Duration;

/// How long npm has to answer the hourly check.
// 15 s: Copilot 2026-12-30, what it was while it shared a server's startup limit; kept, not measured
const NPM_WAIT: Duration = Duration::from_secs(15);
const REGISTRY: &str = "https://registry.npmjs.org";

pub(super) fn read_config(root: &Path) -> Result<(String, Value), String> {
    let text = std::fs::read_to_string(root.join("agent.json"))
        .map_err(|e| format!("cannot read agent.json: {e}"))?;
    let config = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text))
        .map_err(|e| format!("invalid agent.json: {e}"))?;
    Ok((text, config))
}

/// Whether a command is `npx`, by name or by its full path, as some `agent.json` files have it (#3850).
fn is_npx(command: &str) -> bool {
    let path = Path::new(command);
    let named = path.is_absolute() || path.components().count() == 1;
    let file = path.file_name().and_then(|name| name.to_str());
    named && matches!(file, Some("npx" | "npx.cmd"))
}

// Only the package argument of this known invocation, never a server name, scope prefix,
// argument to another program, version range, or npm option.
pub(super) fn version(entry: &McpServerEntry) -> Option<Version> {
    let McpEntryTransport::Stdio { command, args, .. } = &entry.transport else {
        return None;
    };
    let [yes, spec, ..] = args.as_slice() else {
        return None;
    };
    if !is_npx(command) || !matches!(yes.as_str(), "-y" | "--yes") {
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
    /// What npm said of `launch`, once it has.
    known: Option<Release>,
    /// The release agent.json names when it needs a newer Ouro than this, and what runs because
    /// of that.
    too_new: Option<(Version, String)>,
}

impl Package {
    /// An older release than the one agent.json names may be the one that runs.
    pub(super) fn running(&self, client: &Client) -> Option<Version> {
        running(client, &self.launch)
    }

    fn knows_launch_fits(&self) -> Option<&Release> {
        self.known
            .as_ref()
            .filter(|known| known.version == self.launch && known.unmet().is_none())
    }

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
        let too_new = self.too_new.as_ref().map(|(_, why)| why);
        let held = self.held.as_ref().filter(|held| {
            choice == Some("auto") && !too_new.is_some_and(|why| why.contains(held.as_str()))
        });
        json!({
            "name": FRIENDS,
            "mode": choice,
            "launch": self.launch.to_string(),
            "running": running.as_ref().map(Version::to_string),
            "published": self.published.as_ref().map(Version::to_string),
            "behind": behind,
            "check_error": self.check_error.as_ref().or(held),
            "too_new": too_new,
            "rollback": self.rollback.as_ref().filter(|_| choice == Some("auto")).map(|(v, why)| json!({"version": v.to_string(), "why": why})),
        })
    }
}

/// The Friends version `client` is connected to: what it says itself, or `launch`, the exact npx
/// invocation that connected, when it says the `0.1.0` that Friends has reported for every alpha.
/// A server of another name, such as a proxy or a fork, says its own version and not that of the
/// Friends behind it.
pub(super) fn running(client: &Client, launch: &Version) -> Option<Version> {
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
                known: None,
                too_new: None,
            });
        }
    }
}

#[derive(Clone, PartialEq)]
struct Release {
    version: Version,
    needs: Option<String>,
}

impl Release {
    fn unmet(&self) -> Option<String> {
        needs_newer_ouro(
            &self.version,
            self.needs.as_deref(),
            ouro_core::build::VERSION,
        )
    }
}

/// What this machine remembers of one server's releases, in `state/`, which isn't synced.
#[derive(Default, PartialEq)]
struct Kept {
    /// The last one that worked here.
    good: Option<Release>,
    /// The last one that needs a newer Ouro, so a start without npm knows too.
    refused: Option<Release>,
}

impl Kept {
    fn path(root: &Path, server: &str) -> PathBuf {
        let file = format!("{}.releases.json", super::sanitize_ident(server));
        root.join("state").join("mcp").join(file)
    }

    fn read(root: &Path, server: &str) -> Self {
        let kept = std::fs::read_to_string(Self::path(root, server))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or_default();
        let release = |key: &str| {
            Some(Release {
                version: Version::parse(kept[key]["version"].as_str()?).ok()?,
                needs: kept[key]["needs"].as_str().map(String::from),
            })
        };
        Self {
            good: release("good"),
            refused: release("refused"),
        }
    }

    fn write(&self, root: &Path, server: &str) -> Result<(), String> {
        let path = Self::path(root, server);
        let folder = path.parent().ok_or("no folder for it")?;
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
        let release = |of: &Option<Release>| {
            of.as_ref()
                .map(|r| json!({"version": r.version.to_string(), "needs": r.needs}))
        };
        let kept = json!({"good": release(&self.good), "refused": release(&self.refused)});
        crate::models::write_atomically(&path, &format!("{kept}\n"))
    }

    fn knows(&self, version: &Version) -> Option<&Release> {
        [&self.good, &self.refused]
            .into_iter()
            .flatten()
            .find(|release| release.version == *version)
    }
}

/// What a start does about a saved release that needs a newer Ouro.
enum Instead {
    /// Run this one, the last that worked on this machine.
    Runs(Release),
    /// Run the saved one all the same, for this reason.
    Saved(String),
}

fn instead(saved: &Version, good: Option<Release>, pinned: bool) -> Instead {
    if pinned {
        return Instead::Saved("agent.json pins it".into());
    }
    match good.filter(|good| good.version.cmp_precedence(saved).is_lt() && good.unmet().is_none()) {
        None => Instead::Saved(
            "this machine remembers no earlier release that works with this Ouro".into(),
        ),
        Some(good) if splits_records(&good.version, saved) => Instead::Saved(format!(
            "{}, the last one that worked on this machine, can't read its records",
            good.version
        )),
        Some(good) => Instead::Runs(good),
    }
}

/// `wanted` is an exact version, or none for the newest release.
fn published(
    registry: &str,
    wanted: Option<&Version>,
    timeout: Duration,
) -> Result<Release, String> {
    let which = wanted.map_or_else(|| "latest".into(), Version::to_string);
    let response = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(timeout)
        .build()
        .get(&format!("{registry}/@ouro.bot%2ffriends/{which}"))
        .call()
        .map_err(|_| "could not reach the public npm registry")?;
    let invalid = "npm did not return an exact Friends release";
    if response.status() != 200 {
        return Err(invalid.into());
    }
    let body = response.into_string().map_err(|_| invalid)?;
    let manifest: Value = serde_json::from_str(&body).map_err(|_| invalid)?;
    // What a saved release needs is the same after it is deprecated.
    if manifest["name"] != FRIENDS || (wanted.is_none() && !manifest["deprecated"].is_null()) {
        return Err(invalid.into());
    }
    let version = Version::parse(manifest["version"].as_str().ok_or(invalid)?)
        .map_err(|_| invalid.to_string())?;
    if wanted.is_some_and(|wanted| *wanted != version) {
        return Err(invalid.into());
    }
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
        let Some(saved) = saved.and_then(version) else {
            return false;
        };
        let ahead = saved.cmp_precedence(&package.launch);
        if package
            .too_new
            .as_ref()
            .is_some_and(|(was, _)| *was != saved)
        {
            package.too_new = None;
        }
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
        // Nor is one already known to need a newer Ouro.
        let too_new = package.too_new.as_ref().map(|(version, _)| version);
        let moved = saved.cmp_precedence(&package.launch).is_gt()
            && failed.as_ref() != Some(&saved)
            && too_new != Some(&saved);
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

impl Servers {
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

    /// Has the next start ask a synthetic registry about releases.
    #[cfg(feature = "stand-in")]
    pub fn registry_on_loopback(&self, port: u16) {
        let _ = self.registry.set(format!("http://127.0.0.1:{port}"));
    }

    /// How long a server may take to start. Only tests set `registry`, and theirs may take longer:
    /// what they check is which release runs, however busy the machine is.
    pub(crate) fn start_limit(&self) -> Duration {
        match self.registry.get() {
            // 2 min: Copilot 2026-12-28, a busy GitHub Mac took over 15 s to start a small Python script; guess, not measured
            Some(_) => self.timeout.max(Duration::from_secs(120)),
            None => self.timeout,
        }
    }

    /// How long a turn waits for a start. Tests that set `registry` wait for all of it.
    pub(crate) fn turn_wait(&self) -> Duration {
        match self.registry.get() {
            Some(_) => self.start_limit(),
            None => self.turn_wait.min(self.timeout),
        }
    }

    /// How long a started server may take over anything but a tool call. Tests that set `registry`
    /// give it as long as a start.
    pub(super) fn message_limit(&self) -> Duration {
        match self.registry.get() {
            Some(_) => self.start_limit(),
            None => self.message_timeout.min(self.timeout),
        }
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

    /// What a start of `server` runs. A saved release that needs a newer Ouro gives way to the
    /// last one that worked on this machine. agent.json keeps its version, for the machines that
    /// can run it. Asks npm only when this machine has another release to go back to and doesn't
    /// know yet what the saved one needs. When npm is silent, the saved one starts.
    /// The slot keeps the saved entry, or the next turn would take the difference for an edit.
    pub(super) fn pick_release(&self, server: &Server, startup: &Startup) -> McpServerEntry {
        let mut entry = server.entry.clone();
        let Some(saved) = version(&entry) else {
            return entry;
        };
        let kept = Kept::read(&self.bundle_root, &entry.name);
        let pinned = self.pins(&entry.name);
        // The hourly check may have asked already: a daemon's first one runs before its first turn.
        let known = {
            let mut inner = self.lock_inner();
            match inner.slot(server).and_then(|slot| slot.package.as_mut()) {
                None => None,
                Some(package) => {
                    // One that stands in for the saved release comes back after a crash, whatever
                    // agent.json has named since.
                    let stands_in = package.launch.cmp_precedence(&saved).is_lt();
                    if stands_in && !pinned && package.knows_launch_fits().is_some() {
                        if let McpEntryTransport::Stdio { args, .. } = &mut entry.transport {
                            args[1] = format!("{FRIENDS}@{}", package.launch);
                        }
                        return entry;
                    }
                    if package.launch != saved {
                        package.launch = saved.clone();
                        package.known = None;
                    }
                    package.known.clone()
                }
            }
        }
        .filter(|known| known.version == saved)
        .or_else(|| kept.knows(&saved).cloned());
        let release = match known {
            Some(release) => release,
            None if kept.good.is_none() || pinned => return entry,
            None => match self.ask_before_start(&saved, startup) {
                Some(release) => release,
                None => return entry,
            },
        };
        self.keep_refused(&entry.name, &release);
        let too_new = release
            .unmet()
            .map(|why| (why, instead(&saved, kept.good, pinned)));
        let mut inner = self.lock_inner();
        let Some(package) = inner.slot(server).and_then(|slot| slot.package.as_mut()) else {
            return entry;
        };
        package.known = Some(release);
        match too_new {
            None => {}
            Some((why, Instead::Saved(because))) => {
                package.too_new =
                    Some((saved, format!("{why}; it runs anyway, because {because}")));
            }
            Some((why, Instead::Runs(good))) => {
                let McpEntryTransport::Stdio { args, .. } = &mut entry.transport else {
                    return entry;
                };
                args[1] = format!("{FRIENDS}@{}", good.version);
                package.too_new = Some((
                    saved,
                    format!(
                        "{why}; {}, the last one that worked on this machine, runs until then",
                        good.version
                    ),
                ));
                package.launch = good.version.clone();
                package.known = Some(good);
            }
        }
        entry
    }

    /// What npm says `saved` needs, if it answers in time.
    fn ask_before_start(&self, saved: &Version, startup: &Startup) -> Option<Release> {
        // Slugger, 2026-12-27: half of the time to start, so the server still has some when npm is
        // slow. Copilot 2026-12-30: and half of what a turn waits, now that a start may take
        // longer than that. Judgements, not measurements.
        let patience = (startup.remaining() / 2).min(self.turn_wait() / 2);
        let registry = self.registry.get().map_or(REGISTRY, String::as_str);
        let (registry, saved) = (registry.to_string(), saved.clone());
        let (tx, rx) = mpsc::sync_channel(1);
        // In a thread of its own, because ureq's timeout doesn't cover a name lookup that hangs.
        let _worker = std::thread::Builder::new().spawn(move || {
            let _ = tx.send(published(&registry, Some(&saved), patience));
        });
        rx.recv_timeout(patience).ok()?.ok()
    }

    fn pins(&self, server: &str) -> bool {
        read_config(&self.bundle_root).is_ok_and(|(_, config)| mode(&config, server) == "pinned")
    }

    /// Remembers the release `server` runs, once it has connected and npm has said that this
    /// Ouro is new enough for it.
    pub(super) fn remember_release(&self, server: &Server) {
        let worked = {
            let mut inner = self.lock_inner();
            inner.slot(server).and_then(|slot| {
                let ServerState::Connected { client, .. } = &slot.state else {
                    return None;
                };
                let good = slot.package.as_ref()?.knows_launch_fits()?;
                (running(client, &good.version).as_ref() == Some(&good.version))
                    .then(|| (server.entry.name.clone(), good.clone()))
            })
        };
        let Some((name, good)) = worked else { return };
        self.keep(&name, |kept| kept.good = Some(good));
    }

    fn keep_refused(&self, server: &str, release: &Release) {
        if release.unmet().is_some() {
            self.keep(server, |kept| kept.refused = Some(release.clone()));
        }
    }

    fn keep(&self, server: &str, change: impl FnOnce(&mut Kept)) {
        // A start and a check may both have something to add.
        let _one_writer = self.lock_inner();
        let before = Kept::read(&self.bundle_root, server);
        let mut kept = Kept::read(&self.bundle_root, server);
        change(&mut kept);
        if kept == before {
            return;
        }
        if let Err(error) = kept.write(&self.bundle_root, server) {
            self.startup_log.emit(
                TelemetryEvent::new(
                    "daemon",
                    "mcp_releases_error",
                    Level::Error,
                    SystemClock.now_ms(),
                )
                .attr("server", self.redactor.redact(server))
                .attr("error", self.redactor.redact(&error)),
            );
        }
    }

    /// Finds out what the release each server launches needs, where that isn't known yet.
    fn check_launches(&self, registry: &str, latest: Option<&Release>) {
        let unknown: Vec<_> = self
            .lock_inner()
            .slots
            .iter()
            .filter_map(|slot| {
                let package = slot.package.as_ref().filter(|p| p.known.is_none())?;
                Some((Arc::clone(&slot.server), package.launch.clone()))
            })
            .collect();
        for (server, launch) in unknown {
            let name = &server.entry.name;
            let release = match latest.filter(|latest| latest.version == launch) {
                Some(latest) => latest.clone(),
                None => match published(registry, Some(&launch), NPM_WAIT) {
                    Ok(release) => release,
                    Err(_) => continue,
                },
            };
            self.keep_refused(name, &release);
            let too_new = release.unmet().map(|why| {
                let good = Kept::read(&self.bundle_root, name).good;
                match instead(&launch, good, self.pins(name)) {
                    Instead::Saved(because) => format!("{why}; it runs anyway, because {because}"),
                    Instead::Runs(good) => format!(
                        "{why}; its next start goes back to {}, the last one that worked on this machine",
                        good.version
                    ),
                }
            });
            let mut inner = self.lock_inner();
            if let Some(package) = inner.slot(&server).and_then(|slot| slot.package.as_mut())
                && package.launch == launch
                && package.known.is_none()
            {
                package.known = Some(release);
                package.too_new = too_new.map(|why| (launch, why));
            }
        }
    }

    /// Remembers a release agent.json names for the next start when it needs a newer Ouro, so that
    /// start knows without npm. Sync can bring one while an older release runs here.
    fn check_saved(&self, registry: &str, latest: Option<&Release>) {
        let Ok((_, config)) = read_config(&self.bundle_root) else {
            return;
        };
        for entry in parse_entries(&config).0 {
            let Some(saved) = version(&entry) else {
                continue;
            };
            let launched = self.lock_inner().slots.iter().any(|slot| {
                slot.server.entry.name == entry.name
                    && (slot.package.as_ref()).is_some_and(|package| package.launch == saved)
            });
            let kept = Kept::read(&self.bundle_root, &entry.name);
            if launched || kept.knows(&saved).is_some() {
                continue;
            }
            let release = match latest.filter(|latest| latest.version == saved) {
                Some(latest) => Ok(latest.clone()),
                None => published(registry, Some(&saved), NPM_WAIT),
            };
            if let Ok(release) = release {
                self.keep_refused(&entry.name, &release);
            }
        }
    }

    /// Starts `next` beside the running release, or in place of one that is down.
    fn try_release(
        &self,
        entry: &McpServerEntry,
        next: &Version,
        budget: &Arc<Startup>,
    ) -> Result<Connection, String> {
        let mut conn = self
            .connect_before(entry, budget)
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
        let latest = url.map(|url| published(url, None, NPM_WAIT));
        self.take_updates(latest.as_ref(), turn, idle);
        if let Some(url) = url {
            let latest = latest.as_ref().and_then(|latest| latest.as_ref().ok());
            self.check_launches(url, latest);
            self.check_saved(url, latest);
        }
        let servers: Vec<_> = {
            let inner = self.lock_inner();
            inner.slots.iter().map(|s| Arc::clone(&s.server)).collect()
        };
        for server in servers {
            self.remember_release(&server);
        }
    }

    fn take_updates(
        &self,
        latest: Option<&Result<Release, String>>,
        turn: Turn,
        idle: impl Fn() -> bool,
    ) {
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
                    .and_then(|slot| slot.candidate(latest, config, turn))
            };
            let Some(candidate) = candidate else { continue };
            if !idle() {
                continue;
            }
            let next = candidate.version;
            let (limit, message) = (self.start_limit(), self.message_limit());
            let budget = Arc::new(Startup {
                trial: candidate.previous.is_none(),
                ..Startup::new(limit, message, self.call_timeout)
            });
            // A server that is down is starting while its new release is tried, so its calls wait
            // as they do for any start. A call to one that is up never waits for the trial.
            match self.lock_inner().slot(&server) {
                Some(slot) if candidate.previous.is_some() => slot.trial = Arc::downgrade(&budget),
                Some(slot) if matches!(slot.state, ServerState::Down) => {
                    slot.state = ServerState::Starting(Arc::clone(&budget));
                }
                _ => continue,
            }
            drop(restarting);
            let trial = unless_it_panics(&budget, || {
                self.try_release(&candidate.entry, &next, &budget)
            })
            .unwrap_or_else(|fault| Err(fault.error));
            let still_idle = idle();
            let mut inner = self.lock_inner();
            if inner.closed {
                return;
            }
            let Some(slot) = inner.slot(&server) else {
                drop(inner);
                continue;
            };
            slot.trial = Weak::new();
            // Whoever waits for it reads the server once this lock is let go, up or down.
            let tried = matches!(&slot.state, ServerState::Starting(s) if Arc::ptr_eq(s, &budget));
            if tried {
                slot.state = ServerState::Down;
                self.start_ended.notify_all();
            }
            // A restart or a call may have won the race during discovery. Never take a
            // live call's connection away or replace a different generation.
            let in_use = match (&slot.state, &candidate.previous) {
                (ServerState::Connected { client, .. }, Some(previous))
                    if previous.ptr_eq(&Arc::downgrade(client)) && client.gone().is_none() =>
                {
                    Arc::strong_count(client) != 1
                }
                (ServerState::Down, None) if tried => false,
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
            package.too_new = None;
            // One another machine saved is looked up by the next hourly check.
            package.known = (package.published.as_ref() == Some(&next)).then(|| Release {
                version: next.clone(),
                needs: package.needs.clone(),
            });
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
    use crate::hands::mcp_client::McpClientTools;

    #[test]
    fn npx_is_known_by_its_full_path_too() {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let full = |name: &str| format!("{root}opt/homebrew/bin/{name}");
        for npx in ["npx", "npx.cmd", &full("npx"), &full("npx.cmd")] {
            assert!(is_npx(npx), "{npx}");
        }
        for other in [
            "",
            "./npx",
            "tools/npx",
            &full("npx-wrapper"),
            &full("npx/run"),
        ] {
            assert!(!is_npx(other), "{other}");
        }
    }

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

    /// An `npx` in `root` that starts a stand-in for whichever release it is given, once nothing
    /// there is called `hold`. One called broken exits.
    #[cfg(unix)]
    fn fake_npx(root: &Path) {
        use std::os::unix::fs::PermissionsExt;

        let npx = root.join("npx");
        // `release` answers with the version that serves the call.
        std::fs::write(
            &npx,
            r#"#!/usr/bin/python3 -ISB
import json, os, sys, time
version = sys.argv[2].split('@')[-1]
while os.path.exists('hold'): time.sleep(0.01)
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
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_is_down_is_starting_while_its_new_release_is_tried() {
        use crate::credentials::CredentialManager;
        use ouro_core::redact::SecretRedactor;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fake_npx(root);
        let config = json!({"name": "ada", "mcpServers": {"friends": {"command": "npx",
            "args": ["-y", format!("{FRIENDS}@1.0.0")], "env": {"PATH": root},
            "autoUpdate": true}}});
        std::fs::write(root.join("agent.json"), config.to_string()).unwrap();
        let redactor = Arc::new(SecretRedactor::new());
        let credentials = Arc::new(CredentialManager::new("ada", Arc::clone(&redactor)));
        let tools = McpClientTools::from_bundle(root, credentials, redactor)
            .with_timeout(Duration::from_secs(600));
        let _ = tools.registry.set("http://127.0.0.1:1".into());
        tools.ensure_connected();
        let answers = || {
            tools
                .call("friends", "release", json!({}))
                .unwrap()
                .unwrap()
        };
        assert_eq!(answers(), "1.0.0");

        // The release that works takes over. One that doesn't leaves the call to the one before.
        for (next, runs) in [("1.1.0", "1.1.0"), ("1.2.0-broken", "1.1.0")] {
            {
                let mut inner = tools.lock_inner();
                let slot = &mut inner.slots[0];
                slot.state = ServerState::Down;
                let package = slot.package.as_mut().unwrap();
                package.published = Version::parse(next).ok();
                package.pending = true;
            }
            std::fs::write(root.join("hold"), "").unwrap();
            std::thread::scope(|scope| {
                scope.spawn(|| tools.check_registry(None, Turn::Alone, || true));
                let deadline = std::time::Instant::now() + Duration::from_secs(60);
                let shown = loop {
                    let shown = tools.status_snapshot()["servers"][0].clone();
                    if shown["status"] == "starting" || std::time::Instant::now() > deadline {
                        break shown;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                };
                let call = scope.spawn(answers);
                std::thread::sleep(Duration::from_millis(200));
                std::fs::remove_file(root.join("hold")).unwrap();
                assert_eq!(shown["start_limit_secs"], 600, "{shown}");
                // After the release comes the note that the server was restarted.
                let said = call.join().unwrap();
                assert_eq!(said.as_str().unwrap().lines().next(), Some(runs));
            });
        }
    }

    #[test]
    #[cfg(unix)]
    fn an_update_and_an_edit_of_the_version_share_one_server() {
        use crate::credentials::CredentialManager;
        use ouro_core::redact::SecretRedactor;
        use ouro_core::telemetry::MemorySink;
        use ouro_core::{ToolCall, ToolContext, ToolExecutor, Trust};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fake_npx(root);
        let save = |version: &str, updates: bool| {
            let config = json!({"name": "ada", "mcpServers": {"friends": {"command": "npx",
                "args": ["-y", format!("{FRIENDS}@{version}")], "env": {"PATH": root},
                "autoUpdate": updates}}});
            std::fs::write(root.join("agent.json"), config.to_string()).unwrap();
            super::super::load_bundle_mcp_entries(root).0
        };
        let log = Arc::new(MemorySink::default());
        // Nothing listens there, so no start asks the real npm.
        let offline = "http://127.0.0.1:1";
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
            let _ = tools.registry.set(offline.into());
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
        let _ = daemon.mcp_tools().registry.set(offline.into());
        let answers = || release(&*daemon.mcp_tools().for_turn());
        assert_eq!(answers(), "1.3.0");
        save("1.4.0", true);
        daemon.refresh_bundle();
        assert_eq!(answers(), "1.3.0");
        let path = root.join("agent.json");
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["autoUpdate"] = json!(false);
        std::fs::write(&path, config.to_string()).unwrap();
        daemon.refresh_bundle();
        assert_eq!(answers(), "1.4.0");

        // An older release that stands in for a saved one this Ouro is too old for isn't an edit:
        // it keeps running from turn to turn, until the file names another.
        let release_of = |version: &str, needs: &str| {
            Some(Release {
                version: Version::parse(version).unwrap(),
                needs: Some(needs.into()),
            })
        };
        let kept = Kept {
            good: release_of("1.4.0", ">=0.0.0"),
            refused: release_of("1.5.0", ">=99.0.0"),
        };
        kept.write(root, "friends").unwrap();
        let edit = |version: &str| {
            let mut config = config.clone();
            config["mcpServers"]["friends"]["args"][1] = json!(format!("{FRIENDS}@{version}"));
            std::fs::write(&path, config.to_string()).unwrap();
            daemon.refresh_bundle();
        };
        let server = || daemon.mcp_tools().status_snapshot()["servers"][0].clone();
        edit("1.5.0");
        assert_eq!(answers(), "1.4.0");
        let stand_in = server();
        assert_eq!(stand_in["package"]["launch"], "1.4.0");
        assert!(stand_in["package"]["too_new"].is_string());
        let version = daemon.mcp_tools().friends_version("friends");
        assert_eq!(version, Version::parse("1.4.0").ok());
        let entries = super::super::load_bundle_mcp_entries(root).0;
        daemon.mcp_tools().reconcile(entries, Vec::new());
        assert_eq!(answers(), "1.4.0");
        assert_eq!(server()["pid"], stand_in["pid"]);

        // It comes back after a crash too, though another such release was saved and checked
        // since and npm is silent.
        let kept = Kept {
            good: release_of("1.4.0", ">=0.0.0"),
            refused: release_of("1.5.1", ">=99.0.0"),
        };
        kept.write(root, "friends").unwrap();
        let pid = stand_in["pid"].as_i64().unwrap().to_string();
        let killed = std::process::Command::new("kill")
            .args(["-9", &pid])
            .status();
        assert!(killed.unwrap().success());
        let mut answer = answers();
        for _ in 0..100 {
            if answer == "1.4.0" && server()["pid"] != stand_in["pid"] {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            answer = answers();
        }
        assert_eq!(answer, "1.4.0");
        assert_ne!(server()["pid"], stand_in["pid"]);
        edit("1.6.0");
        assert_eq!(answers(), "1.6.0");
        assert!(server()["package"]["too_new"].is_null());
    }
}
