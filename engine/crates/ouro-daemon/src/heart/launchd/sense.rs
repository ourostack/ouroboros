//! Restarts one sense: for `doctor --fix`, for `ouro-v2 restart --sense`, and by itself when one
//! goes silent and doesn't reconnect, or never connects after the daemon starts.

use super::{Runner, Service, agents_dir, senses, system};
use crate::Daemon;
use ouro_core::ouro_cli::{agent_word, shell_word};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_host::host::Host;
use ouro_sense_sdk::waiting::is_waiting;
use std::path::Path;
use std::sync::PoisonError;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

// 30 s: the longest a sense built before ourostack/ouroboros#5962 waits between tries, and one like
// that can run beside this daemon; derived.
const RECONNECTS: Duration = Duration::from_secs(30);
/// How long launchd is given between its steps.
const PAUSE: Duration = Duration::from_secs(1);
// 3 tries: v1's, src/heart/daemon/sense-manager.ts BLUEBUBBLES_STALE_PROOF_MAX_DOUBLINGS,
// before the agent hears of it, seven and a half minutes in; guess.
const TELL_AFTER: u32 = 3;
// 1 h: Claude 2026-12-27, the longest wait between tries, and how long a sense has to stay up
// for its next silence to count as a new one; guess.
const LONGEST: Duration = Duration::from_secs(3600);

// 2 min: Copilot 2026-12-28, so that a sense starting along with the daemon on a busy Mac isn't
// taken for a hung one, which still comes back within minutes; guess.
const STARTING: Duration = Duration::from_secs(120);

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

    /// How often `id` was restarted for being silent and whether the agent was told, unless it has
    /// been well for a while since.
    fn silent_restarts(&self, id: &str) -> (u32, bool) {
        let all = self.silent_restarts.lock();
        let all = all.unwrap_or_else(PoisonError::into_inner);
        let recent = |at: u64| self.clock().now_ms().saturating_sub(at) <= as_ms(LONGEST);
        all.get(id)
            .filter(|(_, at, _)| recent(*at))
            .map_or((0, false), |(n, _, told)| (*n, *told))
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
    recover(daemon, host, id, reconnected, RECONNECTS);
}

/// The same for one that hasn't connected since the daemon started. It may only be starting too,
/// so it gets longer.
pub(crate) fn recover_missing(daemon: &Daemon, host: &Host, id: &str, connected: &Receiver<()>) {
    recover(daemon, host, id, connected, STARTING);
}

fn recover(daemon: &Daemon, host: &Host, id: &str, reconnected: &Receiver<()>, patience: Duration) {
    Recovery {
        daemon,
        id,
        run: &system,
        agents_dir: &agents_dir(),
        pause: PAUSE,
        patience,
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
    pause: Duration,
    /// The shortest wait before a try.
    patience: Duration,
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
        // A job a failed reload let go of, which nothing else would load again.
        let mut unloaded = None;
        // Looks in a row that found nothing to restart, which aren't tries.
        let mut looks = 0;
        loop {
            let (tries, told) = self.daemon.silent_restarts(self.id);
            let first = RECONNECTS;
            let doubled = first.saturating_mul(1 << (tries + looks).min(7));
            let wait = doubled.max(self.patience).min(LONGEST);
            if (self.over)(wait) || !self.enabled() {
                return;
            }
            if (self.connected)() {
                continue;
            }
            let bundle = self.daemon.bundle().root();
            let was_unloaded = unloaded.is_some();
            let job = match unloaded.take() {
                Some(job) => Ok(job),
                None => sense_job(self.run, self.agents_dir, bundle, self.id),
            };
            // With no job here it may run on another machine, or launchd was too busy to say.
            // One that waits on purpose isn't hung, and restarting it can't help.
            let waits = is_waiting(bundle, self.id);
            let job = match job {
                Ok(job) if !waits => job,
                job => {
                    unloaded = job.ok().filter(|_| was_unloaded);
                    looks += 1;
                    if tries > 0 {
                        self.note(tries, told);
                    }
                    continue;
                }
            };
            looks = 0;
            let able = job.loadable(self.run);
            // Asking launchd takes seconds on a busy Mac, and it may have reconnected meanwhile.
            if (self.connected)() {
                continue;
            }
            let tell = !told && tries >= TELL_AFTER;
            if tell {
                self.tell(failed.as_deref());
            }
            let done = able.and_then(|()| self.restart(&job, tries));
            if done.is_err() && !job.loaded(self.run) {
                unloaded = Some(job);
            }
            let now_ms = self.note(tries + 1, told || tell);
            let done = done.map_err(|why| self.daemon.redactor().redact(&why));
            failed = done.as_ref().err().cloned();
            let event = restarted(self.id, "its launchd job", done, now_ms);
            self.daemon.sink.emit(event);
        }
    }

    /// Keeps how many tries there were and whether the agent was told, as of now, which it returns.
    fn note(&self, tries: u32, told: bool) -> u64 {
        let now_ms = self.daemon.clock().now_ms();
        let all = self.daemon.silent_restarts.lock();
        all.unwrap_or_else(PoisonError::into_inner)
            .insert(self.id.into(), (tries, now_ms, told));
        now_ms
    }

    /// Whether the agent still has this sense on. One it can't tell about counts as on.
    fn enabled(&self) -> bool {
        let bundle = self.daemon.bundle();
        let fresh = bundle.reload_if_changed().ok().flatten();
        let agent = &fresh.as_ref().unwrap_or(bundle).agent;
        agent.senses.get(self.id).is_some_and(|sense| sense.enabled)
    }

    /// Ends the process and has launchd start the job again. The first try keeps the job loaded, so
    /// nothing is lost if the daemon stops partway. Later ones load it afresh, since a job whose
    /// program was replaced can refuse to start.
    fn restart(&self, job: &Service, tries: u32) -> Result<(), String> {
        let target = job.target();
        // It answers nothing, so it won't end when asked, and launchd would wait 20 s for it.
        let _ = (self.run)("launchctl", &["kill", "SIGKILL", &target]);
        if tries > 0 {
            return job.reload(self.run, self.pause);
        }
        // Without -k, which would also end the process launchd may have started by now.
        (self.run)("launchctl", &["kickstart", &target]).map(drop)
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
        if let Err(e) = self.daemon.wake_agent("", title, prompt) {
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
        /// Whether the hung process is still there: launchd starts no second one beside it.
        hung: Cell<bool>,
        reloads: Cell<usize>,
        /// How many looks at the job launchd fails.
        unread: Cell<usize>,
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
                hung: Cell::new(true),
                reloads: Cell::new(0),
                unread: Cell::new(0),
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
                ("launchctl", ["print", "gui/501/ouro.mail"]) => {
                    if self.unread.get() > 0 {
                        self.unread.set(self.unread.get() - 1);
                        return Err("launchd is busy".into());
                    }
                    match self.loaded.get() {
                        true => ok,
                        false => Err("Could not find service".into()),
                    }
                }
                ("launchctl", ["kill", "SIGKILL", "gui/501/ouro.mail"]) => {
                    assert!(!self.disabled.get());
                    self.hung.set(false);
                    ok
                }
                ("launchctl", ["bootout", "gui/501/ouro.mail"]) => {
                    assert!(!self.hung.get(), "launchd would wait 20 s for it");
                    self.loaded.set(false);
                    self.reloads.set(self.reloads.get() + 1);
                    ok
                }
                ("launchctl", ["kickstart", "gui/501/ouro.mail"] | ["bootstrap", "gui/501", _]) => {
                    if self.refuse.get() > 0 {
                        self.refuse.set(self.refuse.get() - 1);
                        return Err("Input/output error".into());
                    }
                    self.loaded.set(true);
                    if !self.hung.replace(true) {
                        self.starts.borrow_mut().push(self.clock.now_ms());
                    }
                    ok
                }
                _ => panic!("unexpected: {program} {args:?}"),
            }
        }

        /// Goes silent now, and is watched until `over`, or for a day.
        fn silent(&self, id: &str, over: impl Fn() -> bool) {
            self.gone(id, RECONNECTS, over);
        }

        fn gone(&self, id: &str, patience: Duration, over: impl Fn() -> bool) {
            let until = self.clock.now_ms() + 24 * 60 * MIN;
            Recovery {
                daemon: &self.daemon,
                id,
                run: &|program, args| self.launchd(program, args),
                agents_dir: self.dir.path(),
                pause: Duration::ZERO,
                patience,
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
        // The first try leaves the job loaded, and each later one loads it afresh.
        assert_eq!(mac.reloads.get(), starts.len() - 1);
    }

    #[test]
    fn a_sense_missing_since_the_daemon_started_gets_time_to_start_before_each_try() {
        let mac = Mac::new();
        mac.gone("mail", STARTING, || mac.starts.borrow().len() == 5);
        let minutes: Vec<u64> = mac.starts.borrow().iter().map(|at| at / MIN).collect();
        assert_eq!(minutes, [2, 4, 6, 10, 18]);
        assert_eq!(mac.told().len(), 1);
    }

    #[test]
    fn a_job_found_only_later_is_tried_from_the_start_and_no_look_counts_as_a_try() {
        let mac = Mac::new();
        mac.loaded.set(false);
        mac.gone("mail", STARTING, || {
            mac.loaded.set(mac.clock.now_ms() > 60 * MIN);
            !mac.starts.borrow().is_empty()
        });
        assert_eq!(mac.starts.borrow().len(), 1);
        assert_eq!(mac.reloads.get(), 0, "as a first try, it keeps the job");
        assert!(mac.told().is_empty());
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
        // The first try, and a whole reload's worth after it.
        mac.refuse.set(1 + super::super::TRIES as usize);
        mac.silent("mail", || !mac.starts.borrow().is_empty());
        assert_eq!(
            *mac.starts.borrow(),
            [210_000],
            "the unloaded job is loaded"
        );
        assert!(mac.loaded.get() && mac.told().is_empty());
        let mac = Mac::new();
        mac.refuse.set(usize::MAX);
        mac.silent("mail", || false);
        assert!(mac.told()[0].1.contains("Input/output error"));
    }

    #[test]
    fn a_job_launchd_could_not_show_when_the_agent_was_due_to_hear_only_delays_that() {
        let mac = Mac::new();
        mac.silent("mail", || {
            if mac.starts.borrow().len() == 3 && mac.told().is_empty() {
                // Fails the look before the fourth try.
                mac.unread.set(usize::from(mac.clock.now_ms() < 8 * MIN));
            }
            false
        });
        let told = mac.told();
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].0, 15 * MIN + 30_000);
    }

    #[test]
    fn a_look_that_fails_late_does_not_have_the_agent_told_again() {
        let mac = Mac::new();
        mac.silent("mail", || {
            // Time passes between the steps too, so an hour's wait ends past the hour.
            mac.clock.advance(1);
            if mac.clock.now_ms() > 10 * 60 * MIN && mac.clock.now_ms() < 11 * 60 * MIN {
                mac.unread.set(1);
            }
            false
        });
        assert_eq!(mac.told().len(), 1);
    }

    #[test]
    fn a_sense_that_waits_on_purpose_is_left_alone_until_it_stops_saying_so() {
        let mac = Mac::new();
        let bundle = mac.daemon.bundle().root();
        ouro_sense_sdk::waiting::waiting(bundle, "mail").unwrap();
        mac.gone("mail", STARTING, || false);
        assert!(mac.starts.borrow().is_empty() && mac.told().is_empty());
        std::fs::write(bundle.join("state/sense-waiting/mail"), "1").unwrap();
        mac.gone("mail", STARTING, || !mac.starts.borrow().is_empty());
        assert_eq!(mac.starts.borrow().len(), 1);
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

    /// The real launchd, and a stand-in sense that stops dead on its first two starts, as a hung
    /// one does: still running, answering nothing. One try starts the job, the next loads it afresh.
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
            "#!/bin/sh\necho $$ >> '{0}'\n[ $(wc -l < '{0}') -gt 2 ] || kill -STOP $$\nexec sleep 600\n",
            starts.display()
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let label = format!("bot.ouro.test.frozen-sense.{}", std::process::id());
        let job = json!({"Label": label, "RunAtLoad": true, "KeepAlive": true,
            "ThrottleInterval": 20, "ProgramArguments":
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
        let froze = |n: usize| {
            until("it froze", &|| {
                pids().get(n).is_some_and(|pid| state(pid).starts_with('T'))
            });
        };
        let waits = Cell::new(0);
        Recovery {
            daemon: &mac.daemon,
            id: "mail",
            run: &system,
            agents_dir: dir,
            pause: Duration::from_millis(100),
            patience: STARTING,
            connected: &|| false,
            over: &|_| {
                let tries = waits.replace(waits.get() + 1);
                if tries < 2 {
                    froze(tries);
                }
                tries == 2
            },
        }
        .run();
        until("it is running again", &|| {
            pids().get(2).is_some_and(|pid| state(pid).starts_with('S'))
        });
        let pids = pids();
        assert_eq!(pids.len(), 3, "each try starts it once");
        for frozen in &pids[..2] {
            assert_eq!(state(frozen), "", "the frozen one is gone");
        }
        assert!(service.loaded(&system));
    }
}
