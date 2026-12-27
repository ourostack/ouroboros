//! Recover one loaded sense without taking its registration away from launchd.

use super::{Runner, Service, agents_dir, printed_arguments, sense_id, senses, system};
use crate::Daemon;
use crate::heart::copies;
use crate::nerves::sense_checks::copy_with;
use ouro_core::ouro_cli::{agent_word, shell_word};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_host::host::Host;
use ouro_sense_sdk::ReconnectPolicy;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// Doctor and `restart --sense` use the same repair as the heartbeat watch. A successful
/// request is not proof of a connection: Doctor checks that separately.
pub fn restart_sense(daemon: &Daemon, id: &str) -> Result<String, String> {
    let job = local_job(daemon, id, &system, &agents_dir(), &copies::report)?;
    kick(&system, &job)?;
    Ok(format!(
        "requested a restart of its launchd job {}",
        job.label
    ))
}

fn local_job(
    daemon: &Daemon,
    id: &str,
    run: Runner<'_>,
    dir: &Path,
    report: &dyn Fn(&Path, u64) -> serde_json::Value,
) -> Result<Service, String> {
    let bundle = daemon.bundle();
    let root = bundle.root();
    let fresh = bundle.reload_if_changed().map_err(|e| e.to_string())?;
    let agent = &fresh.as_ref().unwrap_or(bundle).agent;
    if !agent.senses.get(id).is_some_and(|s| s.enabled) {
        return Err(format!("sense-{id} is not enabled for {}", agent.name));
    }
    if daemon.is_paused() || daemon.is_sense_paused(id) {
        return Err(format!("sense-{id} is paused"));
    }
    let notes = report(root, daemon.clock().now_ms());
    if copy_with(&notes, id).is_some() || daemon.copies().is_some_and(|c| c.is_elsewhere(None, id))
    {
        return Err(format!(
            "another machine last reported sense-{id} connected"
        ));
    }
    let mut jobs = senses(run, dir, root)
        .into_iter()
        .filter(|(name, _)| name == id);
    let (_, job) = jobs
        .next()
        .ok_or_else(|| format!("no loaded launchd job runs sense-{id} for this bundle"))?;
    if jobs.next().is_some() {
        return Err(format!(
            "more than one loaded job runs sense-{id} for this bundle"
        ));
    }
    job.loadable(run)?;
    // A plist may have changed since login. Never kick a label now running another bundle.
    let loaded = run("launchctl", &["print", &job.target()])?;
    let args = printed_arguments(&loaded);
    if args.as_deref().and_then(|a| sense_id(a, root)) != Some(id) {
        return Err(format!(
            "cannot confirm that {} runs sense-{id} for this bundle",
            job.label
        ));
    }
    Ok(job)
}

fn kick(run: Runner<'_>, job: &Service) -> Result<(), String> {
    // Serialize with Doctor and explicit restarts in other processes, without a new lock file.
    let file = std::fs::File::open(&job.plist).map_err(|e| e.to_string())?;
    file.try_lock()
        .map_err(|e| format!("cannot lock {} for restart: {e}", job.label))?;
    run("launchctl", &["kickstart", "-k", &job.target()]).map(drop)
}

pub(crate) fn recover_silent(daemon: &Daemon, host: &Host, id: &str, cancel: Receiver<()>) {
    recover(daemon, id, &system, &agents_dir(), |delay| {
        cancel.recv_timeout(delay) != Err(RecvTimeoutError::Timeout)
            || daemon.stopping.is_cancelled()
            || host.is_connected(id)
    });
}

fn recover(
    daemon: &Daemon,
    id: &str,
    run: Runner<'_>,
    dir: &Path,
    cancelled: impl Fn(Duration) -> bool,
) {
    // #3737, 2026-12-27: allow one full SDK reconnect interval before intervening.
    // This lane chose v1's three doublings to bound disruption before asking the
    // agent for help, a starting estimate rather than a measured startup time.
    const ATTEMPTS: u32 = 3;
    let mut delay = ReconnectPolicy::default().max;
    let mut attempts = 0;
    while !cancelled(delay) {
        let job = local_job(daemon, id, run, dir, &copies::report);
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
        let job = match job {
            Ok(job) => job,
            Err(why) => {
                event("sense_restart_skipped", &why);
                return;
            }
        };
        if attempts == ATTEMPTS {
            let agent = agent_word(daemon.bundle().root());
            let title = format!("sense-{id} has not reconnected");
            let prompt = format!(
                "sense-{id} stopped sending heartbeats and did not reconnect after {attempts} \
                 restart attempts on this machine. Messages may not be getting through. \
                 Check `ouro-v2 doctor --agent {agent} --sense {}` before taking further action.",
                shell_word(id)
            );
            if let Err(e) = daemon.wake_agent(title, prompt) {
                event("sense_restart_notice_failed", &e.to_string());
            }
            return;
        }
        match kick(run, &job) {
            Ok(()) => event("sense_restart_requested", &job.label),
            Err(why) => event("sense_restart_failed", &why),
        }
        attempts += 1;
        delay *= 2;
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
            for id in ["mail", "voice", "teams"] {
                let job = json!({"Label": id, "ProgramArguments": [
                    format!("/bin/sense-{id}"), "--sense-socket", root.join("state/sense.sock")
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
                    Err("unloaded".into())
                }
                ("launchctl", ["print", target]) => {
                    let id = target.strip_prefix("gui/501/").unwrap();
                    let socket = self.daemon.bundle().root().join("state/sense.sock");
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

        fn watch(&self, cancel: impl Fn() -> bool) {
            recover(
                &self.daemon,
                "mail",
                &|p, a| self.run(p, a),
                self.dir.path(),
                |delay| {
                    self.clock.advance(delay.as_millis() as u64);
                    cancel()
                },
            );
        }
    }

    #[test]
    fn failed_start_and_started_but_disconnected_back_off_then_wake_the_agent_once() {
        let mac = Mac::new();
        mac.watch(|| false);
        assert_eq!(*mac.kicks.borrow(), [30_000, 90_000, 210_000]);
        let wakes = mac
            .daemon
            .arc_store()
            .unwrap()
            .list_scheduled_tasks()
            .unwrap();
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
            assert!(
                mac.daemon
                    .arc_store()
                    .unwrap()
                    .list_scheduled_tasks()
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn a_reconnection_while_looking_up_the_job_also_cancels_the_restart() {
        let mac = Mac::new();
        let connected = Cell::new(false);
        recover(
            &mac.daemon,
            "mail",
            &|p, a| {
                if a == ["print", "gui/501/mail"] {
                    connected.set(true);
                }
                mac.run(p, a)
            },
            mac.dir.path(),
            |_| connected.get(),
        );
        assert!(connected.get() && mac.kicks.borrow().is_empty());
    }

    #[test]
    fn never_restart_a_remote_disabled_unloaded_or_reassigned_job() {
        let mac = Mac::new();
        let run = |p: &str, a: &[&str]| mac.run(p, a);
        let check = |id: &str| local_job(&mac.daemon, id, &run, mac.dir.path(), &copies::report);
        assert!(check("teams").unwrap_err().contains("not enabled"));
        assert!(check("unknown").is_err());
        for alive in [true, false] {
            let notes = |_: &Path, _: u64| {
                json!([{
                    "here":false, "alive":alive, "senses":["mail"], "name":"other"
                }])
            };
            let result = local_job(&mac.daemon, "mail", &run, mac.dir.path(), &notes);
            assert!(result.unwrap_err().contains("another machine"));
        }
        mac.disabled.set(true);
        mac.watch(|| false);
        mac.disabled.set(false);
        mac.loaded.set(false);
        assert!(check("mail").unwrap_err().contains("no loaded launchd job"));
        mac.watch(|| false);
        mac.loaded.set(true);
        let moved = |p: &str, a: &[&str]| match p {
            "launchctl" => run(p, a).map(|s| s.replace("sample.ouro", "other.ouro")),
            _ => run(p, a),
        };
        let result = local_job(&mac.daemon, "mail", &moved, mac.dir.path(), &copies::report);
        assert!(result.unwrap_err().contains("cannot confirm"));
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
    }
}
