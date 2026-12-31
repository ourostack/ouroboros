//! Why a daemon ended before it answered. Nobody reads the output of one started in the
//! background, by launchd or by systemd, so it leaves its reason in the bundle and `up` reads it.

use crate::Reached;
use crate::ax::AxErrorShape;
use ouro_core::Clock as _;
use ouro_daemon::control_api::{ControlClient, Startup};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

/// How long a start must look over before `up` calls it ended without a reason: the daemon lets
/// go of its startup lock just before it writes one. 3 seconds: chosen by the up-says-why lane on
/// 2026-12-28 (ourostack/ouroboros#4687), a guess well above the milliseconds that write takes,
/// for a computer too busy to get to it at once.
const SETTLES: Duration = Duration::from_secs(3);

/// How long the holder of the startup lock has to show it is a daemon: one says so just after it
/// takes the lock. 2 seconds: chosen by the up-says-why lane on 2026-12-29
/// (ourostack/ouroboros#4687), a guess well above the milliseconds that takes, for a busy computer.
const SAYS_WHO: Duration = Duration::from_secs(2);

/// How long a daemon tries to leave its reason while `up` reads an older one, since Windows doesn't
/// replace a file that is open. 2 seconds: chosen by slugger-mini-ouroboros-3824 on 2026-12-31, a
/// guess well above the milliseconds a read takes and below [`SETTLES`], when `up` stops looking.
const REPLACES: Duration = Duration::from_secs(2);

/// The problem of a daemon that found another one starting.
pub(crate) const LOST: &str = "another daemon is starting";

#[derive(Serialize, Deserialize)]
struct Left {
    pid: u32,
    at_ms: u64,
    error: AxErrorShape,
}

fn path(root: &Path) -> PathBuf {
    root.join("state/daemon.start-failed.json")
}

pub(crate) fn now_ms() -> u64 {
    ouro_core::SystemClock.now_ms()
}

/// Why a daemon couldn't take the startup lock: `LOST` only when another daemon took it, however
/// far that one has got since.
pub(crate) fn no_lock(root: &Path, error: &std::io::Error) -> String {
    let until = Instant::now() + SAYS_WHO;
    while error.kind() == std::io::ErrorKind::WouldBlock {
        // Let go of already: it was a daemon's, whose start is over.
        if Startup::active(root).is_some() || !Startup::held(root) {
            return LOST.into();
        }
        if Instant::now() >= until {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    format!("cannot take the daemon startup lock: {error}")
}

/// Leaves this daemon's reason, unless another daemon has the bundle: that one's start is what
/// counts, and this one only lost to it.
pub(crate) fn leave(root: &Path, error: &AxErrorShape) {
    if error.problem == LOST || Startup::active(root).is_some() {
        return;
    }
    let left = Left {
        pid: std::process::id(),
        at_ms: now_ms(),
        error: error.clone(),
    };
    let kept = std::fs::create_dir_all(root.join("state"))
        .and_then(|()| tempfile::NamedTempFile::new_in(root.join("state")))
        .and_then(|mut file| {
            serde_json::to_writer(&mut file, &left)?;
            let until = Instant::now() + REPLACES;
            while let Err(open) = file.persist(path(root)) {
                if !cfg!(windows) || Instant::now() >= until {
                    return Err(open.error);
                }
                file = open.file;
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(())
        });
    if let Err(e) = kept {
        crate::printing::say_err!("cannot keep why the daemon did not start: {e}");
    }
}

/// A daemon that started leaves no older reason behind.
pub(crate) fn clear(root: &Path) {
    let _ = std::fs::remove_file(path(root));
}

/// The reason a daemon left at or after `since_ms`: the daemon `pid`, where that is known.
fn left(root: &Path, since_ms: u64, pid: Option<u32>) -> Option<AxErrorShape> {
    let left: Left = serde_json::from_slice(&std::fs::read(path(root)).ok()?).ok()?;
    (left.at_ms >= since_ms && pid.is_none_or(|pid| pid == left.pid)).then_some(left.error)
}

/// Watches a daemon that was just started for an end before it answers.
pub(crate) struct Watch<'a> {
    root: &'a Path,
    since_ms: u64,
    /// The daemon, when this process started it.
    child: Option<Child>,
    seen_starting: bool,
    over_since: Option<Instant>,
}

pub(crate) enum Ended {
    Because(AxErrorShape),
    /// It said nothing; how it exited, where that is known.
    Unexplained(Option<String>),
}

impl<'a> Watch<'a> {
    pub(crate) fn new(root: &'a Path, since_ms: u64, child: Option<Child>) -> Self {
        Self {
            root,
            since_ms,
            child,
            seen_starting: false,
            over_since: None,
        }
    }

    /// How the start ended; `None` while a daemon is starting or runs, however slowly.
    pub(crate) fn ended(&mut self) -> Option<Ended> {
        let pid = self.child.as_ref().map(Child::id);
        if Startup::in_progress(self.root) {
            // launchd or systemd is at it again: the start seen before this one ended.
            if self.child.is_none() && self.over_since.is_some() {
                let because = left(self.root, self.since_ms, pid);
                return Some(because.map_or(Ended::Unexplained(None), Ended::Because));
            }
            self.seen_starting = true;
            self.over_since = None;
            return None;
        }
        let exit = self
            .child
            .as_mut()
            .and_then(|c| c.try_wait().ok().flatten());
        let because = left(self.root, self.since_ms, pid);
        let may_be_over = exit.is_some() || (self.child.is_none() && self.seen_starting);
        if because.is_none() && !may_be_over {
            return None;
        }
        if !matches!(
            Reached::look(self.root, ControlClient::DEFAULT_READ_TIMEOUT),
            Reached::Gone
        ) {
            self.over_since = None;
            return None;
        }
        if let Some(error) = because {
            return Some(Ended::Because(error));
        }
        (self.over_since.get_or_insert_with(Instant::now).elapsed() >= SETTLES)
            .then(|| Ended::Unexplained(exit.map(|status| status.to_string())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_daemon::control_api::DaemonPhase;

    fn bundle() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        dir
    }

    fn exited() -> Child {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--no-such-flag")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        child
    }

    fn reason() -> AxErrorShape {
        crate::failure("up", "control_api_error", "made up".into(), "try".into())
            .error
            .unwrap()
    }

    #[test]
    fn a_reason_is_left_while_an_older_one_is_being_read() {
        let dir = bundle();
        leave(dir.path(), &reason());
        let reading = std::fs::File::open(path(dir.path())).unwrap();
        let read = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(reading);
        });
        let newer = AxErrorShape {
            problem: "newer".into(),
            ..reason()
        };
        leave(dir.path(), &newer);
        read.join().unwrap();
        assert_eq!(left(dir.path(), 0, None).unwrap().problem, "newer");
    }

    #[test]
    fn a_daemon_still_starting_is_never_called_ended() {
        let dir = bundle();
        leave(dir.path(), &reason());
        let starting = Startup::begin(dir.path()).unwrap();
        let mut watch = Watch::new(dir.path(), 0, None);
        assert!(watch.ended().is_none());
        std::thread::sleep(SETTLES + Duration::from_millis(200));
        assert!(watch.ended().is_none(), "slow is not ended");
        drop(starting);
        assert!(matches!(watch.ended(), Some(Ended::Because(e)) if e.problem == "made up"));
    }

    #[test]
    fn a_daemon_that_lost_to_another_start_leaves_no_reason() {
        let dir = bundle();
        let mut starting = Startup::begin(dir.path()).unwrap();
        leave(dir.path(), &reason());
        assert!(left(dir.path(), 0, None).is_none());
        let refused = Startup::begin(dir.path()).err().unwrap();
        starting.set_phase(DaemonPhase::Running).unwrap();
        assert_eq!(no_lock(dir.path(), &refused), LOST, "it runs by now");
        leave(dir.path(), &reason());
        assert!(left(dir.path(), 0, None).is_none());
        let mut lost = reason();
        lost.problem = no_lock(dir.path(), &refused);
        drop(starting);
        assert_eq!(no_lock(dir.path(), &refused), LOST, "that start is over");
        leave(dir.path(), &lost);
        assert!(left(dir.path(), 0, None).is_none());
    }

    #[test]
    fn another_starts_reason_is_not_this_ones() {
        let dir = bundle();
        leave(dir.path(), &reason());
        let mut own = Watch::new(dir.path(), 0, Some(exited()));
        assert!(own.ended().is_none(), "another daemon left that");
        assert!(left(dir.path(), 0, Some(std::process::id())).is_some());
    }

    #[test]
    fn a_service_that_keeps_ending_and_starting_is_reported() {
        let dir = bundle();
        let first = Startup::begin(dir.path()).unwrap();
        let mut watch = Watch::new(dir.path(), 0, None);
        assert!(watch.ended().is_none());
        drop(first);
        assert!(watch.ended().is_none());
        let _again = Startup::begin(dir.path()).unwrap();
        assert!(matches!(watch.ended(), Some(Ended::Unexplained(None))));
    }

    #[test]
    fn an_older_reason_is_not_this_starts() {
        let dir = bundle();
        leave(dir.path(), &reason());
        let mut watch = Watch::new(dir.path(), now_ms() + 60_000, None);
        assert!(watch.ended().is_none());
    }

    #[test]
    fn a_daemon_that_ends_without_a_word_is_reported_once_it_settles() {
        let dir = bundle();
        let started = Startup::begin(dir.path()).unwrap();
        let mut by_launchd = Watch::new(dir.path(), 0, None);
        assert!(by_launchd.ended().is_none());
        drop(started);
        let mut own = Watch::new(dir.path(), 0, Some(exited()));
        assert!(by_launchd.ended().is_none() && own.ended().is_none());
        std::thread::sleep(SETTLES + Duration::from_millis(200));
        assert!(matches!(by_launchd.ended(), Some(Ended::Unexplained(None))));
        assert!(matches!(own.ended(), Some(Ended::Unexplained(Some(_)))));
    }
}
