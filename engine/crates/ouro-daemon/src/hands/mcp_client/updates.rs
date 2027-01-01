//! Keep the serving connection until an exact replacement has answered discovery. The
//! version in agent.json is the last one that worked, including for the next daemon start. Another
//! machine may have saved one that needs a newer Ouro than this machine has, so each machine also
//! remembers the last one that worked on it, and starts that instead ([`McpClientTools::pick_release`]).

use super::{
    Client, Connection, McpClientTools, McpEntryTransport, McpServerEntry, ServerSlot, ServerState,
    Startup, Status, parse_entries,
};
use crate::agent_json::{McpEdit, edit_mcp};
use crate::friends_living::FRIENDS_PACKAGE as FRIENDS;
use crate::heart::copies::Turn;
use crate::heart::scheduler::DEFAULT_SCHEDULER_TICK;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{Clock, SystemClock};
use semver::{Version, VersionReq};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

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

/// Whether two entries differ in nothing but the exact Friends version they launch.
fn same_launch(ours: &McpServerEntry, theirs: &McpServerEntry) -> bool {
    let (Some(_), Some(version)) = (version(ours), version(theirs)) else {
        return false;
    };
    let mut moved = ours.clone();
    if let McpEntryTransport::Stdio { args, .. } = &mut moved.transport {
        args[1] = format!("{FRIENDS}@{version}");
    }
    moved == *theirs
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
    /// Why an update that is on waits.
    held: Option<String>,
    rollback: Option<(Version, String)>,
    /// What npm said of `launch`, once it has.
    known: Option<Release>,
    /// The release agent.json names when it needs a newer Ouro than this, and what runs because
    /// of that.
    too_new: Option<(Version, String)>,
}

impl Package {
    fn knows_launch_fits(&self) -> Option<&Release> {
        self.known
            .as_ref()
            .filter(|known| known.version == self.launch && known.unmet().is_none())
    }

    /// Friends queues writes to its records inside one process, so two that both answer calls could
    /// lose one. A release waits for the call the old one is working on (#6366).
    fn wait_for_call(&mut self, server: &str, next: &Version) {
        self.pending = true;
        self.held = Some(format!(
            "{next} goes in once the call `{server}` is working on now has ended"
        ));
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
        let choice = config.map(|root| mode(root, &slot.entry.name));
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

/// Whether the server behind `client` is on a call, one that nobody waits for any more among them.
fn working(client: &Arc<Client>) -> bool {
    Arc::strong_count(client) != 1 || client.works_on_given_up()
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
        if mode(&config, &self.entry.name) != "auto" {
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
        let ours = entries.iter().find(|e| same_launch(&self.entry, e));
        let Some(saved) = ours.and_then(version) else {
            package.held = Some("server settings changed; run `ouro-v2 restart`".into());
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
            package.held = Some(format!(
                "{newest} goes in once this machine has heard which of the agent's others are up"
            ));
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
                if working(client) {
                    package.wait_for_call(&self.entry.name, &next);
                    return None;
                }
                Some(Arc::downgrade(client))
            }
            // The new release may be the one that starts.
            ServerState::Connected { .. } => None,
            ServerState::Down if self.previous_start.strong_count() == 0 => None,
            // Its first use is what starts it, and doctor says so.
            ServerState::Pending => return None,
            _ => {
                package.held = Some(format!(
                    "{next} goes in once the start of `{}` that is under way has ended",
                    self.entry.name
                ));
                return None;
            }
        };
        let mut entry = self.entry.clone();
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
    pub(crate) fn check_updates(&self, hourly: bool, turn: Turn) {
        let registry = self.registry.get().map_or(REGISTRY, String::as_str);
        self.check_registry(hourly.then_some(registry), turn);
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

    /// Exercise the production check against a synthetic registry in CLI tests.
    #[cfg(feature = "stand-in")]
    pub fn check_updates_on_loopback(&self, port: Option<u16>, turn: Turn) {
        if self.update_due(port.is_some()) {
            let url = port.map(|port| format!("http://127.0.0.1:{port}"));
            self.check_registry(url.as_deref(), turn);
        }
    }

    /// What a start of server `idx` runs. A saved release that needs a newer Ouro gives way to the
    /// last one that worked on this machine. agent.json keeps its version, for the machines that
    /// can run it. Asks npm only when this machine has another release to go back to and doesn't
    /// know yet what the saved one needs. When npm is silent, the saved one starts.
    pub(super) fn pick_release(
        &self,
        idx: usize,
        entry: McpServerEntry,
        startup: &Startup,
    ) -> McpServerEntry {
        let Some(saved) = version(&entry) else {
            return entry;
        };
        let kept = Kept::read(&self.bundle_root, &entry.name);
        // The hourly check may have asked already: a daemon's first one runs before its first turn.
        let known = {
            let inner = self.lock_inner();
            let package = inner.slots.get(idx).and_then(|slot| slot.package.as_ref());
            package.and_then(|package| package.known.clone())
        }
        .filter(|known| known.version == saved)
        .or_else(|| kept.knows(&saved).cloned());
        let pinned = self.pins(&entry.name);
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
        let Some(slot) = inner.slots.get_mut(idx) else {
            return entry;
        };
        let Some(package) = &mut slot.package else {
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
                let McpEntryTransport::Stdio { args, .. } = &mut slot.entry.transport else {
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
        slot.entry.clone()
    }

    /// What npm says `saved` needs, if it answers in time.
    fn ask_before_start(&self, saved: &Version, startup: &Startup) -> Option<Release> {
        // Slugger, 2026-12-27: half of what is left, so the server still has time to start when
        // npm is slow. A judgement, not a measurement.
        let patience = startup.remaining() / 2;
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

    /// Remembers the release server `idx` runs, once it has connected and npm has said that this
    /// Ouro is new enough for it.
    pub(super) fn remember_release(&self, idx: usize) {
        let worked = {
            let inner = self.lock_inner();
            inner.slots.get(idx).and_then(|slot| {
                let ServerState::Connected { client, .. } = &slot.state else {
                    return None;
                };
                let good = slot.package.as_ref()?.knows_launch_fits()?;
                (running(client, &good.version).as_ref() == Some(&good.version))
                    .then(|| (slot.entry.name.clone(), good.clone()))
            })
        };
        let Some((server, good)) = worked else { return };
        self.keep(&server, |kept| kept.good = Some(good));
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
            .enumerate()
            .filter_map(|(idx, slot)| {
                let package = slot.package.as_ref().filter(|p| p.known.is_none())?;
                Some((idx, slot.entry.name.clone(), package.launch.clone()))
            })
            .collect();
        for (idx, server, launch) in unknown {
            let release = match latest.filter(|latest| latest.version == launch) {
                Some(latest) => latest.clone(),
                None => match published(registry, Some(&launch), super::DEFAULT_CONNECT_TIMEOUT) {
                    Ok(release) => release,
                    Err(_) => continue,
                },
            };
            self.keep_refused(&server, &release);
            let too_new = release.unmet().map(|why| {
                let good = Kept::read(&self.bundle_root, &server).good;
                match instead(&launch, good, self.pins(&server)) {
                    Instead::Saved(because) => format!("{why}; it runs anyway, because {because}"),
                    Instead::Runs(good) => format!(
                        "{why}; its next start goes back to {}, the last one that worked on this machine",
                        good.version
                    ),
                }
            });
            let mut inner = self.lock_inner();
            if let Some(package) = inner.slots[idx].package.as_mut()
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
                slot.entry.name == entry.name
                    && (slot.package.as_ref()).is_some_and(|package| package.launch == saved)
            });
            let kept = Kept::read(&self.bundle_root, &entry.name);
            if launched || kept.knows(&saved).is_some() {
                continue;
            }
            let release = match latest.filter(|latest| latest.version == saved) {
                Some(latest) => Ok(latest.clone()),
                None => published(registry, Some(&saved), super::DEFAULT_CONNECT_TIMEOUT),
            };
            if let Ok(release) = release {
                self.keep_refused(&entry.name, &release);
            }
        }
    }

    fn try_release(&self, entry: &McpServerEntry, next: &Version) -> Result<Connection, String> {
        let budget = Arc::new(Startup::new(self.start_limit(), self.call_timeout));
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

    fn check_registry(&self, url: Option<&str>, turn: Turn) {
        // The hourly look doesn't come again for an hour, so it waits for a trial under way.
        let checking = match url {
            Some(_) => self.update_lock.lock().ok(),
            None => self.update_lock.try_lock().ok(),
        };
        let Some(_checking) = checking else { return };
        let latest = url.map(|url| published(url, None, super::DEFAULT_CONNECT_TIMEOUT));
        self.take_updates(latest.as_ref(), turn);
        if let Some(url) = url {
            let latest = latest.as_ref().and_then(|latest| latest.as_ref().ok());
            self.check_launches(url, latest);
            self.check_saved(url, latest);
        }
        for idx in 0..self.restart_locks.len() {
            self.remember_release(idx);
        }
    }

    /// Whether the connection a release is to replace is on a call, which its status then says.
    fn waits_for_call(&self, idx: usize, previous: &Option<Weak<Client>>, next: &Version) -> bool {
        let mut inner = self.lock_inner();
        let closed = inner.closed;
        let slot = &mut inner.slots[idx];
        let on_a_call = !closed
            && matches!((&slot.state, previous), (ServerState::Connected { client, .. }, Some(previous))
                if previous.ptr_eq(&Arc::downgrade(client)) && client.gone().is_none() && working(client));
        if on_a_call && let Some(package) = &mut slot.package {
            package.wait_for_call(&slot.entry.name, next);
        }
        on_a_call
    }

    fn take_updates(&self, latest: Option<&Result<Release, String>>, turn: Turn) {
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
            // What the hourly look found is kept nowhere else, so it waits for a restart under way.
            let restarting = match latest {
                Some(_) => self.restart_locks[idx].lock().ok(),
                None => self.restart_locks[idx].try_lock().ok(),
            };
            let Some(restarting) = restarting else {
                continue;
            };
            let config = read_config(&self.bundle_root);
            let candidate = {
                let mut inner = self.lock_inner();
                if inner.closed {
                    return;
                }
                inner.slots[idx].candidate(latest, config, turn)
            };
            let Some(candidate) = candidate else { continue };
            // A call to a server that is down waits for the new release's answer. One to a server
            // that is up never waits for the trial.
            let _restarting = candidate.previous.is_none().then_some(restarting);
            let next = candidate.version;
            let trial = self.try_release(&candidate.entry, &next);
            // A release that has started is kept for the end of a call, not started over and over.
            let tried = Instant::now();
            while trial.is_ok()
                && tried.elapsed() < DEFAULT_SCHEDULER_TICK
                && self.waits_for_call(idx, &candidate.previous, &next)
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            let mut inner = self.lock_inner();
            if inner.closed {
                return;
            }
            let slot = &mut inner.slots[idx];
            // A restart or a call may have won the race during discovery. Never take a
            // live call's connection away or replace a different generation.
            let in_use = match (&slot.state, &candidate.previous) {
                (ServerState::Connected { client, .. }, Some(previous))
                    if previous.ptr_eq(&Arc::downgrade(client)) && client.gone().is_none() =>
                {
                    working(client)
                }
                (ServerState::Connected { client, .. }, None) if client.gone().is_some() => false,
                (ServerState::Down, None) => false,
                _ => continue,
            };
            let Some(package) = &mut slot.package else {
                continue;
            };
            package.pending = false;
            package.held = None;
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
            if in_use {
                package.wait_for_call(&candidate.entry.name, &next);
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
                let untouched =
                    read_config(&self.bundle_root).is_ok_and(|(text, _)| text == candidate.config);
                if untouched || conn.client.gone().is_some() {
                    package.rollback = Some((next, self.redactor.redact(&e)));
                } else {
                    // Someone changed a setting meanwhile, which says nothing of the release. The
                    // next look goes by what the file says now.
                    package.pending = true;
                }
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
            slot.entry = candidate.entry;
            slot.tools = conn.tools;
            slot.boot_failures = 0;
            slot.boot_retry_at = None;
            slot.stderr_file = self.keep_stderr(&slot.entry.name, None);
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
}
