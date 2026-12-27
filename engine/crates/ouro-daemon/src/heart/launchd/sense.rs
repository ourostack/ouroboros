//! Recover one loaded sense without taking its registration away from launchd.

use super::{
    Runner, Service, agents_dir, printed_arguments, sense_definition, sense_id, system,
    unique_endpoint,
};
use crate::heart::copies;
use crate::nerves::sense_checks::copy_with;
use crate::{
    Daemon,
    control_api::{ControlClient, read_descriptor},
};
use ouro_core::ouro_cli::{agent_word, shell_word};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_host::host::Host;
use ouro_sense_sdk::ReconnectPolicy;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
enum Block {
    #[error("{0}")]
    Leave(String),
    #[error("{0}")]
    Unknown(String),
}

impl From<String> for Block {
    fn from(why: String) -> Self {
        Self::Unknown(why)
    }
}

/// An absent sense in an unreadable note is not evidence of local ownership.
fn ownership(id: &str, notes: &Value, observing: bool) -> Result<(), Block> {
    if notes["off"] == copies::SYNC_OFF {
        return Ok(());
    }
    if copy_with(notes, id).is_some() {
        return Err(Block::Leave(format!(
            "another machine last reported sense-{id} connected"
        )));
    }
    let uncertain = || {
        Block::Unknown(format!(
            "cannot tell whether another machine runs sense-{id}; check this agent's copies"
        ))
    };
    let peers = notes
        .as_array()
        .filter(|all| !all.is_empty())
        .ok_or_else(uncertain)?;
    if !observing
        || peers.iter().any(|c| {
            c["here"] != true
                && (c["unreadable"] == true
                    || !c["senses"].is_array()
                    || (c["stopped"] == true
                        && c["seen_s_ago"].as_u64() < Some(copies::SILENT / 1000)))
        })
    {
        return Err(uncertain());
    }
    Ok(())
}

struct Location {
    socket: PathBuf,
    observing: bool,
    notes: Value,
}

fn observed(senses: &Value, id: &str, how: SenseRestart) -> Result<bool, String> {
    let current = senses["senses"]
        .as_array()
        .and_then(|all| all.iter().find(|s| s["id"] == id))
        .ok_or("the running daemon does not know this sense")?;
    if current["enabled"] != true || current["paused"] != false || senses["paused"] != false {
        return Err(format!(
            "cannot confirm that sense-{id} is enabled and unpaused"
        ));
    }
    if current["elsewhere"] == true {
        return Err(format!(
            "the daemon last heard sense-{id} on another machine"
        ));
    }
    if matches!(how, SenseRestart::Reload) && current["connected"] != false {
        return Err(format!("sense-{id} is no longer known to be disconnected"));
    }
    // Older daemons cannot vouch for a synced sense's ownership.
    Ok(senses["hears_copies"] == true && current["elsewhere"] == false)
}

fn location(daemon: &Daemon, request: Option<(&str, SenseRestart)>) -> Result<Location, String> {
    let root = daemon.bundle().root();
    let desc = read_descriptor(root)
        .filter(|d| d.agent == daemon.bundle().agent.name)
        .ok_or("cannot identify this agent's running daemon")?;
    let socket = desc
        .sense_socket
        .as_deref()
        .map(Path::new)
        .filter(|s| s.is_absolute())
        .ok_or("cannot identify the daemon's sense socket")?;
    let observing = if let Some((id, how)) = request {
        let status = ControlClient::from_descriptor(&desc).status()?;
        if status["agent"] != desc.agent
            || status["sense_socket"].as_str() != desc.sense_socket.as_deref()
        {
            return Err("the daemon's agent or sense socket changed".into());
        }
        observed(&status["senses"], id, how)?
    } else {
        if desc.pid != std::process::id() {
            return Err("another daemon now owns this bundle".into());
        }
        daemon.copies().is_some_and(|c| c.observing())
    };
    let notes = copies::report(root, daemon.clock().now_ms());
    // The diagnostic report also says "off" when it couldn't read agent.json.
    // A repair needs to know that sync really is off before trusting that alone.
    if notes["off"] == copies::SYNC_OFF {
        let text = std::fs::read_to_string(root.join("agent.json")).map_err(|e| e.to_string())?;
        let config: Value =
            serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
        if config["sync"]["enabled"] == true || daemon.copies().is_some() {
            return Err("cannot verify this agent's copies".into());
        }
    }
    Ok(Location {
        socket: socket.into(),
        observing,
        notes,
    })
}

#[derive(Clone, Copy)]
pub enum SenseRestart {
    /// Restart only the process, leaving the registered job in place.
    InPlace,
    /// Doctor's explicit repair also picks up corrected launch settings from disk.
    Reload,
}

/// A successful request is not proof of a connection: Doctor checks that separately.
pub fn restart_sense(daemon: &Daemon, id: &str, how: SenseRestart) -> Result<String, String> {
    let job = local_job(daemon, id, &system, &agents_dir(), || {
        location(daemon, Some((id, how)))
    })
    .map_err(|why| why.to_string())?;
    restart(&system, &job, how)
}

fn local_job(
    daemon: &Daemon,
    id: &str,
    run: Runner<'_>,
    dir: &Path,
    locate: impl FnOnce() -> Result<Location, String>,
) -> Result<Service, Block> {
    let bundle = daemon.bundle();
    let fresh = bundle.reload_if_changed().map_err(|e| e.to_string())?;
    let agent = &fresh.as_ref().unwrap_or(bundle).agent;
    if !agent.senses.get(id).is_some_and(|s| s.enabled) {
        return Err(Block::Leave(format!(
            "sense-{id} is not enabled for {}",
            agent.name
        )));
    }
    if let Some(store) = daemon.report_store().map_err(|e| e.to_string())?
        && (store
            .flag(crate::PAUSE_CONTROL_FLAG)
            .map_err(|e| e.to_string())?
            || store
                .flag(&format!("{}:{id}", crate::PAUSE_CONTROL_FLAG))
                .map_err(|e| e.to_string())?)
    {
        return Err(Block::Leave(format!("sense-{id} is paused")));
    }
    let here = locate()?;
    if daemon.copies().is_some_and(|c| c.is_elsewhere(None, id)) {
        return Err(Block::Leave(format!(
            "another machine last reported sense-{id} connected"
        )));
    }
    ownership(id, &here.notes, here.observing)?;
    let ambiguous = || Block::Unknown(format!("sense-{id} has conflicting connection arguments"));
    let mut found = None;
    for file in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let path = file.map_err(|e| e.to_string())?.path();
        if !path.extension().is_some_and(|ext| ext == "plist") {
            continue;
        }
        let Some(definition) = sense_definition(run, path, &here.socket, Some(id))? else {
            continue;
        };
        if !definition.unique {
            return Err(ambiguous());
        }
        if found.replace(definition.job).is_some() {
            return Err(Block::Unknown(format!(
                "more than one job defines sense-{id} for this socket"
            )));
        }
    }
    let job = found
        .ok_or_else(|| Block::Leave(format!("no launchd job runs sense-{id} for this socket")))?;
    if job.disabled(run)? {
        return Err(Block::Leave(format!("{} is disabled", job.label)));
    }
    // A plist may have changed since login. Never kick a label now running another bundle.
    let loaded = match run("launchctl", &["print", &job.target()]) {
        Err(e) if e.contains("Could not find service") => {
            return Err(Block::Leave(format!("{} is not loaded", job.label)));
        }
        result => result?,
    };
    let args = printed_arguments(&loaded)
        .ok_or_else(|| Block::Unknown(format!("cannot read the arguments of {}", job.label)))?;
    if sense_id(&args, &here.socket) != Some(id) {
        return Err(Block::Leave(format!(
            "cannot confirm that {} runs sense-{id} for this bundle",
            job.label
        )));
    }
    if !unique_endpoint(&args) {
        return Err(ambiguous());
    }
    Ok(job)
}

fn restart(run: Runner<'_>, job: &Service, how: SenseRestart) -> Result<String, String> {
    // Serialize with Doctor and explicit restarts in other processes, without a new lock file.
    let file = std::fs::File::open(&job.plist).map_err(|e| e.to_string())?;
    file.try_lock()
        .map_err(|e| format!("cannot lock {} for restart: {e}", job.label))?;
    match how {
        SenseRestart::InPlace => {
            run("launchctl", &["kickstart", "-k", &job.target()])?;
            Ok(format!(
                "requested a restart of its launchd job {}",
                job.label
            ))
        }
        SenseRestart::Reload => {
            job.reload(run, Duration::from_secs(1))?;
            Ok(format!("reloaded its launchd job {}", job.label))
        }
    }
}

pub(crate) fn recover_silent(daemon: &Daemon, host: &Host, id: &str, cancel: Receiver<()>) {
    recover(
        daemon,
        id,
        &system,
        || {
            let job = local_job(daemon, id, &system, &agents_dir(), || {
                location(daemon, None)
            });
            // The link becomes addressable before the handshake reply is written. Defer
            // during that write, but only the host's confirmed handshake ends this watch.
            if host.is_connected(id) {
                return Err(Block::Unknown("a handshake is in progress".into()));
            }
            job
        },
        |delay| {
            cancel.recv_timeout(delay) != Err(RecvTimeoutError::Timeout)
                || daemon.stopping.is_cancelled()
        },
    );
}

fn recover(
    daemon: &Daemon,
    id: &str,
    run: Runner<'_>,
    inspect: impl Fn() -> Result<Service, Block>,
    cancelled: impl Fn(Duration) -> bool,
) {
    // #3737, 2026-12-27: allow one full SDK reconnect interval before intervening.
    // This lane chose v1's three doublings to bound disruption before asking the
    // agent for help, a starting estimate rather than a measured startup time.
    const ATTEMPTS: u32 = 3;
    let mut delay = ReconnectPolicy::default().max;
    let mut attempts = 0;
    for round in 0..=ATTEMPTS {
        if cancelled(delay) {
            return;
        }
        let job = inspect();
        if cancelled(Duration::ZERO) {
            return;
        }
        let event = |what, detail: &str| {
            daemon.sink.emit(
                TelemetryEvent::new("daemon", what, Level::Warn, daemon.clock().now_ms())
                    .attr("sense_id", id)
                    .attr("detail", daemon.redactor().redact(detail)),
            );
        };
        match job {
            Err(Block::Leave(why)) => {
                event("sense_restart_skipped", &why);
                return;
            }
            Err(Block::Unknown(why)) => event("sense_restart_inspection_failed", &why),
            Ok(job) if round < ATTEMPTS => {
                attempts += 1;
                match restart(run, &job, SenseRestart::InPlace) {
                    Ok(_) => event("sense_restart_requested", &job.label),
                    Err(why) => event("sense_restart_failed", &why),
                }
            }
            Ok(_) => {}
        }
        if round < ATTEMPTS {
            delay *= 2;
            continue;
        }
        let agent = agent_word(daemon.bundle().root());
        let title = format!("sense-{id} has not reconnected");
        let tried = if attempts == ATTEMPTS {
            format!("It did not reconnect after {attempts} restart attempts.")
        } else {
            format!(
                "It did not reconnect. Some checks could not confirm a safe local restart. Restart attempts: {attempts}."
            )
        };
        let prompt = format!(
            "sense-{id} stopped sending heartbeats on this machine. {tried} \
             Messages may not be getting through. Check `ouro-v2 doctor --agent {agent} --sense {}` \
             before taking further action.",
            shell_word(id)
        );
        if let Err(e) = daemon.wake_agent(title, prompt) {
            event("sense_restart_notice_failed", &e.to_string());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use ouro_core::exec::{Clock, ManualClock};
    use serde_json::json;
    use std::cell::{Cell, RefCell};
    use std::sync::Arc;

    struct Mac {
        dir: tempfile::TempDir,
        daemon: Daemon,
        clock: Arc<ManualClock>,
        kicks: RefCell<Vec<u64>>,
        loaded: Cell<bool>,
        disabled: Cell<bool>,
    }

    impl Mac {
        fn new() -> Self {
            Self::on("state/sense.sock")
        }

        fn on(endpoint: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("sample.ouro");
            std::fs::create_dir_all(root.join("psyche")).unwrap();
            std::fs::write(root.join("psyche/SOUL.md"), "I answer.").unwrap();
            let agent = json!({
                "name": "sample",
                "outward": {"provider": "synthetic", "model": "m1"},
                "inner": {"provider": "synthetic", "model": "m1"},
                "senses": {"mail": true, "voice": true, "teams": false},
            });
            std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
            let socket = root.join(endpoint);
            crate::control_api::write_descriptor(
                &root,
                &crate::DaemonDescriptor {
                    pid: std::process::id(),
                    agent: "sample".into(),
                    addr: String::new(),
                    token: String::new(),
                    started_at_ms: 1,
                    sense_socket_id: None,
                    sense_socket: Some(socket.display().to_string()),
                },
            )
            .unwrap();
            for id in ["mail", "voice", "teams"] {
                let job = json!({"Label": id, "ProgramArguments": [
                    format!("/bin/sense-{id}"), "--sense-socket", socket
                ]});
                std::fs::write(dir.path().join(format!("{id}.plist")), job.to_string()).unwrap();
            }
            let clock = Arc::new(ManualClock::new(0));
            let daemon = Daemon::open(root).unwrap().with_clock(clock.clone());
            Self {
                dir,
                daemon,
                clock,
                kicks: RefCell::default(),
                loaded: Cell::new(true),
                disabled: Cell::new(false),
            }
        }

        fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
            match (program, args) {
                ("id", ["-u"]) => Ok("501".into()),
                ("plutil", ["-convert", "json", "-o", "-", file]) => {
                    Ok(std::fs::read_to_string(file).unwrap())
                }
                ("launchctl", ["print-disabled", "gui/501"]) if self.disabled.get() => {
                    Ok("\"mail\" => disabled".into())
                }
                ("launchctl", ["print-disabled", "gui/501"] | ["print", "gui/501"]) => {
                    Ok(String::new())
                }
                ("launchctl", ["print", "gui/501/mail"]) if !self.loaded.get() => {
                    Err("Could not find service \"mail\" in domain for user gui: 501".into())
                }
                ("launchctl", ["print", target]) => {
                    let id = target.strip_prefix("gui/501/").unwrap();
                    let socket = location(&self.daemon, None).unwrap().socket;
                    Ok(format!(
                        "arguments = {{\n/bin/sense-{id}\n--sense-socket\n{}\n}}",
                        socket.display()
                    ))
                }
                ("launchctl", ["kickstart", "-k", "gui/501/mail"]) => {
                    assert!(self.loaded.get() && !self.disabled.get());
                    self.kicks.borrow_mut().push(self.clock.now_ms());
                    if self.kicks.borrow().len() == 1 {
                        Err("couldn't start".into())
                    } else {
                        Ok("started".into())
                    }
                }
                _ => panic!("unexpected operation: {program} {args:?}"),
            }
        }

        fn job(&self, id: &str, run: Runner<'_>) -> Result<Service, Block> {
            local_job(&self.daemon, id, run, self.dir.path(), || {
                location(&self.daemon, None)
            })
        }

        fn watch_with(
            &self,
            inspect: impl Fn() -> Result<Service, Block>,
            cancel: impl Fn() -> bool,
        ) {
            recover(
                &self.daemon,
                "mail",
                &|p, a| self.run(p, a),
                inspect,
                |delay| {
                    self.clock.advance(delay.as_millis() as u64);
                    cancel()
                },
            );
        }

        fn watch(&self, cancel: impl Fn() -> bool) {
            self.watch_with(|| self.job("mail", &|p, a| self.run(p, a)), cancel);
        }

        fn wakes(&self) -> Vec<ouro_arc::ScheduledTask> {
            self.daemon
                .arc_store()
                .unwrap()
                .list_scheduled_tasks()
                .unwrap()
        }
    }

    #[test]
    fn failed_start_and_started_but_disconnected_back_off_then_wake_the_agent_once() {
        let mac = Mac::new();
        mac.watch(|| false);
        assert_eq!(*mac.kicks.borrow(), [30_000, 90_000, 210_000]);
        let wakes = mac.wakes();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].next_run_ms, Some(450_000));
        assert!(
            wakes[0]
                .prompt
                .contains("did not reconnect after 3 restart attempts")
        );
        assert!(
            wakes[0]
                .prompt
                .contains("ouro-v2 doctor --agent sample --sense mail")
        );
        assert!(mac.loaded.get());
    }

    #[test]
    fn a_reconnection_cancels_the_first_or_next_restart_and_the_notice() {
        for after in 0..=3 {
            let mac = Mac::new();
            mac.watch(|| mac.kicks.borrow().len() == after);
            assert_eq!(mac.kicks.borrow().len(), after);
            assert!(mac.wakes().is_empty());
        }
    }

    #[test]
    fn a_reconnection_while_looking_up_the_job_also_cancels_the_restart() {
        let mac = Mac::new();
        let connected = Cell::new(false);
        mac.watch_with(
            || {
                mac.job("mail", &|p, a| {
                    if a == ["print", "gui/501/mail"] {
                        connected.set(true);
                    }
                    mac.run(p, a)
                })
            },
            || connected.get(),
        );
        assert!(connected.get() && mac.kicks.borrow().is_empty());
    }

    #[test]
    fn never_restart_a_remote_disabled_unloaded_or_reassigned_job() {
        let mac = Mac::new();
        let run = |p: &str, a: &[&str]| mac.run(p, a);
        let check = |id: &str| mac.job(id, &run);
        assert!(
            check("teams")
                .unwrap_err()
                .to_string()
                .contains("not enabled")
        );
        assert!(check("unknown").is_err());
        mac.disabled.set(true);
        mac.watch(|| false);
        mac.disabled.set(false);
        mac.loaded.set(false);
        assert!(
            check("mail")
                .unwrap_err()
                .to_string()
                .contains("not loaded")
        );
        mac.watch(|| false);
        mac.loaded.set(true);
        let moved = |p: &str, a: &[&str]| match p {
            "launchctl" => run(p, a).map(|s| s.replace("sample.ouro", "other.ouro")),
            _ => run(p, a),
        };
        let result = mac.job("mail", &moved);
        assert!(result.unwrap_err().to_string().contains("cannot confirm"));
        assert!(mac.kicks.borrow().is_empty());
        // A deliberate unload after the first failed attempt is not ours to undo.
        mac.watch(|| {
            if !mac.kicks.borrow().is_empty() {
                mac.loaded.set(false);
            }
            false
        });
        assert_eq!(mac.kicks.borrow().len(), 1);
        assert!(!mac.loaded.get());
        assert!(mac.wakes().is_empty());
    }

    #[test]
    fn unknown_ownership_is_rechecked_without_touching_the_job_and_remote_is_left_alone() {
        let peer =
            |alive| json!([{"name":"other", "here":false, "alive":alive, "senses":["mail"]}]);
        for (notes, observing, unknown) in [
            (peer(true), true, false),
            (peer(false), false, false),
            (json!([{"here":false, "unreadable":true}]), true, true),
            (json!([{"here":false, "senses":[]}]), false, true),
            (json!([]), true, true),
            (json!({"off":copies::NO_REMOTE}), false, true),
        ] {
            let mac = Mac::new();
            mac.watch_with(
                || {
                    local_job(
                        &mac.daemon,
                        "mail",
                        &|_, _| panic!("must not touch launchd"),
                        mac.dir.path(),
                        || {
                            Ok(Location {
                                notes: notes.clone(),
                                observing,
                                socket: mac.dir.path().into(),
                            })
                        },
                    )
                },
                || false,
            );
            assert!(mac.loaded.get() && mac.kicks.borrow().is_empty());
            let wakes = mac.wakes();
            assert_eq!(wakes.len(), usize::from(unknown), "{notes}");
            if unknown {
                assert!(wakes[0].prompt.contains("Restart attempts: 0"));
                assert_eq!(wakes[0].next_run_ms, Some(450_000));
            }
        }
    }

    #[test]
    fn both_cli_repairs_respect_the_live_daemons_remembered_owner() {
        let mut live = json!({"paused":false, "hears_copies":true, "senses":[
            {"id":"mail","enabled":true,"paused":false,"connected":false,"elsewhere":true}
        ]});
        for how in [SenseRestart::InPlace, SenseRestart::Reload] {
            assert!(
                observed(&live, "mail", how)
                    .unwrap_err()
                    .contains("another machine")
            );
        }
        live["senses"][0]["elsewhere"] = Value::Null;
        assert!(!observed(&live, "mail", SenseRestart::InPlace).unwrap());
        live["senses"][0]["elsewhere"] = json!(false);
        assert!(observed(&live, "mail", SenseRestart::InPlace).unwrap());
    }

    #[test]
    fn an_ambiguous_listener_blocks_setup_but_not_recovery_of_another_sense() {
        let mac = Mac::new();
        let run = |p: &str, a: &[&str]| {
            let text = mac.run(p, a)?;
            if p == "plutil" && a[4].ends_with("voice.plist") {
                let mut v: Value = serde_json::from_str(&text).unwrap();
                v["ProgramArguments"]
                    .as_array_mut()
                    .unwrap()
                    .splice(1..1, [json!("--sense-socket"), json!("/other.sock")]);
                return Ok(v.to_string());
            }
            Ok(text)
        };
        let jobs = super::super::defined_senses(&run, mac.dir.path(), mac.daemon.bundle().root());
        assert!(jobs.iter().any(|(id, _)| id == "voice"));
        assert!(mac.job("voice", &run).is_err());
        assert!(mac.job("mail", &run).is_ok());
    }

    #[test]
    fn a_refused_repair_never_upgrades_an_old_database() {
        let mac = Mac::new();
        let db = ouro_arc::bundle_db_path(mac.daemon.bundle().root());
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE old_state (id INTEGER)")
            .unwrap();
        drop(conn);
        let before = std::fs::read(&db).unwrap();
        let result = local_job(
            &mac.daemon,
            "mail",
            &|_, _| panic!("must not touch launchd"),
            mac.dir.path(),
            || Err("no running daemon".into()),
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(&db).unwrap(), before);
    }

    #[test]
    fn custom_endpoint_must_be_the_only_socket_on_disk_and_in_the_loaded_job() {
        for disk in [true, false] {
            let mac = Mac::on("state/custom.sock");
            assert!(mac.job("mail", &|p, a| mac.run(p, a)).is_ok());
            let duplicate = |p: &str, a: &[&str]| {
                let text = mac.run(p, a)?;
                if disk && p == "plutil" {
                    let mut v: Value = serde_json::from_str(&text).unwrap();
                    v["ProgramArguments"]
                        .as_array_mut()
                        .unwrap()
                        .extend([json!("--sense-socket"), json!("/other.sock")]);
                    return Ok(v.to_string());
                }
                if !disk && a == ["print", "gui/501/mail"] {
                    return Ok(text.replace("\n}", "\n--sense-socket\n/other.sock\n}"));
                }
                Ok(text)
            };
            mac.watch_with(|| mac.job("mail", &duplicate), || false);
            assert!(mac.kicks.borrow().is_empty() && mac.loaded.get());
            assert_eq!(mac.wakes().len(), 1);
        }
    }

    #[test]
    fn a_synced_bundle_that_cannot_verify_its_copies_never_assumes_sync_is_off() {
        let mac = Mac::new();
        let path = mac.daemon.bundle().root().join("agent.json");
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["sync"] = json!({"enabled":true});
        // Bundle loading accepts a byte-order mark. A reader that doesn't cannot prove ownership.
        std::fs::write(path, format!("\u{feff}{config}")).unwrap();
        mac.watch(|| false);
        assert!(mac.kicks.borrow().is_empty() && mac.loaded.get());
        assert_eq!(mac.wakes().len(), 1);
    }

    #[test]
    fn inspection_errors_back_off_without_hiding_persistent_failure() {
        for fail_at in [
            &[30_000][..],
            &[30_000, 90_000, 210_000, 450_000],
            &[450_000],
        ] {
            let mac = Mac::new();
            let failed = |p: &str, a: &[&str]| {
                if a == ["print", "gui/501/mail"] && fail_at.contains(&mac.clock.now_ms()) {
                    return Err("launchd did not answer".into());
                }
                mac.run(p, a)
            };
            mac.watch_with(|| mac.job("mail", &failed), || false);
            let expected: Vec<_> = [30_000, 90_000, 210_000]
                .into_iter()
                .filter(|t| !fail_at.contains(t))
                .collect();
            assert_eq!(*mac.kicks.borrow(), expected);
            assert!(mac.loaded.get());
            let wakes = mac.wakes();
            assert_eq!(wakes.len(), 1);
            assert_eq!(wakes[0].next_run_ms, Some(450_000));
            assert!(
                wakes[0]
                    .prompt
                    .contains("doctor --agent sample --sense mail")
            );
        }
    }

    #[test]
    fn doctor_reloads_corrected_settings_for_the_verified_job() {
        let mac = Mac::new();
        let plist = mac.dir.path().join("mail.plist");
        let mut job: Value =
            serde_json::from_str(&std::fs::read_to_string(&plist).unwrap()).unwrap();
        job["ProgramArguments"]
            .as_array_mut()
            .unwrap()
            .extend([json!("--listen"), json!("127.0.0.1:9001")]);
        std::fs::write(&plist, job.to_string()).unwrap();
        let run = |p: &str, a: &[&str]| match (p, a) {
            ("launchctl", ["bootout", "gui/501/mail"]) => {
                assert!(mac.loaded.replace(false));
                Ok(String::new())
            }
            ("plutil", ["-insert", ..]) => Ok(String::new()),
            ("launchctl", ["bootstrap", "gui/501", path]) => {
                assert_eq!(Path::new(path), plist);
                assert!(
                    std::fs::read_to_string(path)
                        .unwrap()
                        .contains("127.0.0.1:9001")
                );
                assert!(!mac.loaded.replace(true));
                Ok(String::new())
            }
            _ => mac.run(p, a),
        };
        let service = mac.job("mail", &run).unwrap();
        let did = restart(&run, &service, SenseRestart::Reload).unwrap();
        assert!(did.contains("reloaded") && mac.loaded.get() && mac.kicks.borrow().is_empty());
    }
}
