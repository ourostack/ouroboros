//! Restarts one sense: for `doctor --fix`, for `ouro-v2 restart --sense`, and by itself when one
//! goes silent and doesn't reconnect.

use super::{Runner, Service, agents_dir, senses, system};
use crate::Daemon;
use ouro_core::ouro_cli::{agent_word, shell_word};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_host::host::Host;
use ouro_sense_sdk::ReconnectPolicy;
use std::path::Path;
use std::sync::PoisonError;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// How long launchd is given between its steps.
const PAUSE: Duration = Duration::from_secs(1);
// 3 tries: v1's, src/heart/daemon/sense-manager.ts BLUEBUBBLES_STALE_PROOF_MAX_DOUBLINGS,
// before the agent hears of it, seven and a half minutes in; guess.
const TELL_AFTER: u32 = 3;
// 1 h: Claude 2026-12-27, the longest wait between tries, and how long a sense has to stay up
// for its next silence to count as a new one; guess.
const LONGEST: Duration = Duration::from_secs(3600);

/// The job that runs `sense-<id>` for `bundle`. launchd having it loaded is what says the sense
/// runs here: one that runs on another machine has none, so it is left alone.
fn sense_job(
    run: Runner<'_>,
    agents_dir: &Path,
    bundle: &Path,
    id: &str,
) -> Result<Service, String> {
    senses(run, agents_dir, bundle)
        .into_iter()
        .find(|(sense, _)| sense == id)
        .map(|(_, service)| service)
        .ok_or_else(|| format!("no launchd job runs sense-{id} for this bundle"))
}

/// Restarts the launchd job that runs `sense-<id>` for `bundle` and names it.
pub fn restart_sense(bundle: &Path, id: &str) -> Result<String, String> {
    let service = sense_job(&system, &agents_dir(), bundle, id)?;
    service.reload(&system, PAUSE)?;
    Ok(format!("restarted its launchd job {}", service.label))
}

impl Daemon {
    /// Starts [`restart_sense`] and answers once the job is known, since a sense that serves the
    /// chat that asked goes down with it.
    pub(crate) fn start_restarting_sense(&self, id: &str) -> Result<(), String> {
        let service = sense_job(&system, &agents_dir(), self.bundle().root(), id)?;
        service.loadable(&system)?;
        let (sink, clock, id) = (self.sink.clone(), self.clock(), id.to_string());
        std::thread::spawn(move || {
            let done = service.reload(&system, PAUSE);
            sink.emit(restarted(&id, &service.label, done, clock.now_ms()));
        });
        Ok(())
    }

    /// How often `id` was restarted for being silent, unless it has been well for a while since.
    fn silent_restarts(&self, id: &str) -> u32 {
        let all = self.silent_restarts.lock();
        let all = all.unwrap_or_else(PoisonError::into_inner);
        let recent = |at: u64| self.clock().now_ms().saturating_sub(at) <= as_ms(LONGEST);
        all.get(id)
            .filter(|(_, at)| recent(*at))
            .map_or(0, |(n, _)| *n)
    }
}

fn as_ms(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

fn restarted(id: &str, label: &str, done: Result<(), String>, now_ms: u64) -> TelemetryEvent {
    let (what, detail) = match done {
        Ok(()) => ("sense_restarted", label.to_string()),
        Err(why) => ("sense_restart_failed", why),
    };
    TelemetryEvent::new("daemon", what, Level::Warn, now_ms)
        .attr("sense_id", id)
        .attr("detail", detail)
}

/// Brings back sense `id`, whose process stopped answering without exiting, unless it reconnects
/// first, which drops the sender of `reconnected`.
pub(crate) fn recover_silent(daemon: &Daemon, host: &Host, id: &str, reconnected: &Receiver<()>) {
    Recovery {
        daemon,
        id,
        run: &system,
        agents_dir: &agents_dir(),
        connected: &|| host.is_connected(id),
        over: &|wait| {
            reconnected.recv_timeout(wait) != Err(RecvTimeoutError::Timeout)
                || daemon.stopping.is_cancelled()
        },
    }
    .run();
}

struct Recovery<'a> {
    daemon: &'a Daemon,
    id: &'a str,
    run: Runner<'a>,
    agents_dir: &'a Path,
    /// Whether the sense has a link, which it does shortly before `over` hears of it.
    connected: &'a dyn Fn() -> bool,
    /// Waits, and says whether the sense reconnected or the daemon is stopping.
    over: &'a dyn Fn(Duration) -> bool,
}

impl Recovery<'_> {
    /// Waits longer before each try, starting with the longest a working sense takes to reconnect.
    /// The agent is told once, and the tries go on.
    fn run(&self) {
        let mut failed = None;
        loop {
            let tries = self.daemon.silent_restarts(self.id);
            let first = ReconnectPolicy::default().max;
            let wait = first.saturating_mul(1 << tries.min(7)).min(LONGEST);
            if (self.over)(wait) || !self.enabled() {
                return;
            }
            if (self.connected)() {
                continue;
            }
            let bundle = self.daemon.bundle().root();
            let job = sense_job(self.run, self.agents_dir, bundle, self.id);
            // One with no job here may run on another machine, and nothing here was tried.
            if tries == TELL_AFTER && job.is_ok() {
                self.tell(failed.as_deref());
            }
            let ready = job.and_then(|job| job.loadable(self.run).map(|()| job));
            // Asking launchd takes seconds on a busy Mac, and it may have reconnected meanwhile.
            if (self.connected)() {
                continue;
            }
            let done = ready.and_then(|job| self.restart(&job));
            let now_ms = self.daemon.clock().now_ms();
            let all = self.daemon.silent_restarts.lock();
            all.unwrap_or_else(PoisonError::into_inner)
                .insert(self.id.into(), (tries + 1, now_ms));
            let done = done.map_err(|why| self.daemon.redactor().redact(&why));
            failed = done.as_ref().err().cloned();
            let event = restarted(self.id, "its launchd job", done, now_ms);
            self.daemon.sink.emit(event);
        }
    }

    /// Whether the agent still has this sense on. One it can't tell about counts as on.
    fn enabled(&self) -> bool {
        let bundle = self.daemon.bundle();
        let fresh = bundle.reload_if_changed().ok().flatten();
        let agent = &fresh.as_ref().unwrap_or(bundle).agent;
        agent.senses.get(self.id).is_some_and(|sense| sense.enabled)
    }

    /// Ends the process and has launchd start the same job again. The job stays loaded all along, so
    /// a daemon that stops partway can't leave the sense without one.
    fn restart(&self, job: &Service) -> Result<(), String> {
        let target = job.target();
        // It answers nothing, so it won't end when asked, and launchd would wait 20 s for it.
        let _ = (self.run)("launchctl", &["kill", "SIGKILL", &target]);
        (self.run)("launchctl", &["kickstart", "-k", &target]).map(|_| ())
    }

    fn tell(&self, failed: Option<&str>) {
        let (id, agent) = (self.id, agent_word(self.daemon.bundle().root()));
        let last = failed.map_or_else(String::new, |why| format!(" The last try failed: {why}."));
        let prompt = format!(
            "sense-{id} keeps going silent on this machine, or hasn't come back. The daemon has \
             tried {TELL_AFTER} times to restart it and goes on trying, at most an hour apart.{last} \
             Messages may not be getting through. `ouro-v2 doctor --agent {agent} --sense {}` says \
             how it is now.",
            shell_word(id)
        );
        let title = format!("sense-{id} doesn't stay connected");
        if let Err(e) = self.daemon.wake_agent(title, prompt) {
            let now_ms = self.daemon.clock().now_ms();
            let event = TelemetryEvent::new("daemon", "sense_restart_untold", Level::Warn, now_ms);
            self.daemon.sink.emit(
                event
                    .attr("sense_id", id)
                    .attr("detail", self.daemon.redactor().redact(&e.to_string())),
            );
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

    const MIN: u64 = 60_000;

    /// A made-up Mac: which jobs launchd has, and when it was asked to start one.
    struct Mac {
        dir: tempfile::TempDir,
        daemon: Daemon,
        clock: Arc<ManualClock>,
        loaded: Cell<bool>,
        disabled: Cell<bool>,
        starts: RefCell<Vec<u64>>,
        /// How many of the next starts launchd refuses.
        refuse: Cell<usize>,
        /// Whether the sense has a link, and whether it gets one while launchd is being asked.
        connected: Cell<bool>,
        reconnects: Cell<bool>,
    }

    impl Mac {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("sample.ouro");
            std::fs::create_dir_all(root.join("psyche")).unwrap();
            std::fs::write(root.join("psyche/SOUL.md"), "I answer.").unwrap();
            let clock = Arc::new(ManualClock::new(0));
            let agent = json!({"name": "sample",
                "outward": {"provider": "synthetic", "model": "m1"},
                "inner": {"provider": "synthetic", "model": "m1"},
                "senses": {"mail": true, "voice": true, "teams": false}});
            std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
            let job = json!({"Label": "ouro.mail", "ProgramArguments":
                ["/bin/sense-mail", "--sense-socket", root.join("state/sense.sock")]});
            std::fs::write(dir.path().join("mail.plist"), job.to_string()).unwrap();
            // Another app's job that has no JSON form must not get in the way.
            std::fs::write(dir.path().join("other.plist"), "").unwrap();
            let daemon = Daemon::open(root).unwrap().with_clock(clock.clone());
            Self {
                dir,
                daemon,
                clock,
                loaded: Cell::new(true),
                disabled: Cell::new(false),
                starts: RefCell::default(),
                refuse: Cell::new(0),
                connected: Cell::new(false),
                reconnects: Cell::new(false),
            }
        }

        fn launchd(&self, program: &str, args: &[&str]) -> Result<String, String> {
            let ok = Ok(String::new());
            match (program, args) {
                ("id", _) => Ok("501".into()),
                ("plutil", ["-convert", .., file]) => {
                    match std::fs::read_to_string(file).unwrap() {
                        text if text.is_empty() => Err("Invalid object in plist".into()),
                        text => Ok(text),
                    }
                }
                ("plutil", ["-insert", ..]) | ("launchctl", ["print", "gui/501"]) => ok,
                ("launchctl", ["print-disabled", _]) if self.disabled.get() => {
                    Ok("\"ouro.mail\" => disabled".into())
                }
                ("launchctl", ["print-disabled", _]) => {
                    self.connected.set(self.reconnects.get());
                    ok
                }
                ("launchctl", ["print", "gui/501/ouro.mail"]) if self.loaded.get() => ok,
                ("launchctl", ["print", "gui/501/ouro.mail"]) => {
                    Err("Could not find service".into())
                }
                ("launchctl", ["kill", "SIGKILL", "gui/501/ouro.mail"]) => {
                    assert!(self.loaded.get() && !self.disabled.get());
                    ok
                }
                ("launchctl", ["kickstart", "-k", "gui/501/ouro.mail"]) => {
                    if self.refuse.get() > 0 {
                        self.refuse.set(self.refuse.get() - 1);
                        return Err("Could not kickstart service".into());
                    }
                    self.starts.borrow_mut().push(self.clock.now_ms());
                    ok
                }
                _ => panic!("unexpected: {program} {args:?}"),
            }
        }

        /// Goes silent now, and is watched until `over`, or for a day.
        fn silent(&self, id: &str, over: impl Fn() -> bool) {
            let until = self.clock.now_ms() + 24 * 60 * MIN;
            Recovery {
                daemon: &self.daemon,
                id,
                run: &|program, args| self.launchd(program, args),
                agents_dir: self.dir.path(),
                connected: &|| self.connected.get(),
                over: &|wait| {
                    self.clock.advance(as_ms(wait));
                    over() || self.clock.now_ms() > until
                },
            }
            .run();
        }

        fn told(&self) -> Vec<(u64, String)> {
            let tasks = self.daemon.arc_store().unwrap().list_scheduled_tasks();
            let tasks = tasks.unwrap().into_iter();
            tasks.map(|t| (t.next_run_ms.unwrap(), t.prompt)).collect()
        }
    }

    #[test]
    fn a_sense_that_stays_down_is_tried_ever_less_often_and_the_agent_hears_once() {
        let mac = Mac::new();
        mac.silent("mail", || false);
        let starts = mac.starts.borrow();
        let half_minutes: Vec<u64> = starts.iter().map(|at| at / 30_000).collect();
        assert_eq!(half_minutes[..8], [1, 3, 7, 15, 31, 63, 127, 247]);
        assert!(starts.windows(2).all(|w| w[1] - w[0] <= 60 * MIN));
        let told = mac.told();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].0, 7 * MIN + 30_000);
        let doctor = "`ouro-v2 doctor --agent sample --sense mail`";
        assert!(told[0].1.contains(doctor), "{told:?}");
        assert!(!told[0].1.contains("failed"), "{told:?}");
    }

    #[test]
    fn a_sense_that_reconnects_is_left_alone_and_nobody_is_told() {
        for after in 0..=3 {
            let mac = Mac::new();
            mac.silent("mail", || mac.starts.borrow().len() == after);
            assert_eq!(mac.starts.borrow().len(), after);
            assert!(mac.told().is_empty());
        }
    }

    #[test]
    fn a_sense_that_hangs_each_time_it_comes_back_waits_longer_and_the_agent_hears() {
        let mac = Mac::new();
        let mut waits = Vec::new();
        for n in 1..=4 {
            let began = mac.clock.now_ms();
            mac.silent("mail", || mac.starts.borrow().len() == n);
            waits.push((mac.starts.borrow()[n - 1] - began) / 1000);
        }
        assert_eq!(waits, [30, 60, 120, 240]);
        assert_eq!(mac.told().len(), 1);
        // Well for over an hour: the next silence starts afresh.
        mac.clock.advance(61 * MIN);
        let began = mac.clock.now_ms();
        mac.silent("mail", || mac.starts.borrow().len() == 5);
        assert_eq!(mac.starts.borrow()[4] - began, 30_000);
    }

    #[test]
    fn a_try_launchd_refuses_is_followed_by_another_and_the_agent_hears_why() {
        let mac = Mac::new();
        mac.refuse.set(1);
        mac.silent("mail", || !mac.starts.borrow().is_empty());
        assert_eq!(*mac.starts.borrow(), [90_000]);
        assert!(mac.told().is_empty());
        let mac = Mac::new();
        mac.refuse.set(usize::MAX);
        mac.silent("mail", || false);
        assert!(mac.told()[0].1.contains("Could not kickstart service"));
    }

    #[test]
    fn a_sense_that_reconnects_while_launchd_is_asked_is_not_killed() {
        let mac = Mac::new();
        mac.reconnects.set(true);
        mac.silent("mail", || false);
        assert!(mac.starts.borrow().is_empty());
        assert!(mac.told().is_empty());
    }

    #[test]
    fn a_sense_with_no_job_here_or_one_turned_off_is_never_started() {
        let started = |mac: &Mac, id: &str| {
            mac.silent(id, || false);
            assert!(mac.starts.borrow().is_empty());
            mac.told()
        };
        // It runs on another machine, or was unloaded on purpose: nothing here was tried.
        assert!(started(&Mac::new(), "voice").is_empty());
        let mac = Mac::new();
        mac.loaded.set(false);
        assert!(started(&mac, "mail").is_empty());
        let mac = Mac::new();
        mac.disabled.set(true);
        assert!(started(&mac, "mail")[0].1.contains("is disabled"));
        // Off in agent.json: nothing to say either.
        assert!(started(&Mac::new(), "teams").is_empty());
    }

    #[test]
    fn a_sense_with_no_job_here_is_not_restarted() {
        let e = restart_sense(Path::new("/no/such.ouro"), "teams").unwrap_err();
        assert_eq!(e, "no launchd job runs sense-teams for this bundle");
    }

    /// The real launchd, and a stand-in sense that stops dead on its first start, as a hung one
    /// does: still running, answering nothing.
    #[cfg(target_os = "macos")]
    #[test]
    fn launchd_brings_a_frozen_sense_back_with_nobody_touching_it() {
        use std::os::unix::fs::PermissionsExt;

        let mac = Mac::new();
        let uid = system("id", &["-u"]).unwrap();
        if system("launchctl", &["print", &format!("gui/{}", uid.trim())]).is_err() {
            return; // nobody is logged in to the desktop, so there are no LaunchAgents
        }
        let (dir, root) = (mac.dir.path(), mac.daemon.bundle().root());
        let (program, starts) = (dir.join("sense-mail"), dir.join("starts"));
        let script = format!(
            "#!/bin/sh\necho $$ >> '{0}'\n[ $(wc -l < '{0}') -gt 1 ] || kill -STOP $$\nexec sleep 600\n",
            starts.display()
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let label = format!("bot.ouro.test.frozen-sense.{}", std::process::id());
        let job = json!({"Label": label, "RunAtLoad": true, "ProgramArguments":
            [program, "--sense-socket", root.join("state/sense.sock")]});
        let plist = dir.join("mail.plist");
        std::fs::write(&plist, job.to_string()).unwrap();
        system("plutil", &["-convert", "xml1", &plist.to_string_lossy()]).unwrap();

        let service = Service::new(&system, &label, plist).unwrap();
        struct Gone<'a>(&'a Service);
        impl Drop for Gone<'_> {
            fn drop(&mut self) {
                self.0.unload(&system, Duration::from_millis(100));
            }
        }
        let _gone = Gone(&service);
        service
            .load(&system, Duration::from_millis(100), false)
            .unwrap();
        let pids = || -> Vec<String> {
            let text = std::fs::read_to_string(&starts).unwrap_or_default();
            text.lines().map(str::to_string).collect()
        };
        let state = |pid: &str| system("ps", &["-o", "stat=", "-p", pid]).unwrap_or_default();
        let until = |what: &str, is: &dyn Fn() -> bool| {
            for _ in 0..600 {
                if is() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!("not within 30 s: {what}");
        };
        until("it froze", &|| {
            pids()
                .first()
                .is_some_and(|pid| state(pid).starts_with('T'))
        });
        let frozen = pids()[0].clone();

        let waits = Cell::new(0);
        Recovery {
            daemon: &mac.daemon,
            id: "mail",
            run: &system,
            agents_dir: dir,
            connected: &|| false,
            over: &|_| waits.replace(waits.get() + 1) == 1,
        }
        .run();
        until("it is running again", &|| {
            pids().get(1).is_some_and(|pid| state(pid).starts_with('S'))
        });
        assert_eq!(state(&frozen), "", "the frozen one is gone");
        assert!(service.loaded(&system));
    }
}
