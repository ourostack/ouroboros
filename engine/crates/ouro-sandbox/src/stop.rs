//! Stopping foreground commands when their owner ends, before another process resumes its turns.

use crate::exec::{
    container_removal, ContainerHandle, Launch, RUNTIME_WAIT, container_running_by, remove_container,
    remove_container_by,
};
use crate::procinfo;
use crate::spec::SandboxError;
#[cfg(windows)]
use crate::windows::{Child, Prepared};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::Child;
use std::process::Command;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
#[cfg(windows)]
use windows_spawn::Job;

/// What a stopped command gets to clean up after itself, and what finding its workers may take.
/// 250 ms: Copilot, 2026-12-22, the grace the MCP client gives a server it stops, enough for a
/// short handler without making a cancelled turn wait (an estimate).
#[cfg(unix)]
const GRACE: Duration = Duration::from_millis(250);

/// How long a process that stops waits for its commands' containers to go. They are removed by
/// processes of their own, which go on after it, and the next start tries again.
/// 2 s: Claude 2027-01-01, under half of the 5 s launchd gives a job it stops, so the last changes
/// still get written (ouroboros#5904); guess.
const CONTAINERS_GO_WITHIN: Duration = Duration::from_secs(2);

/// The foreground commands running now. Held while one is let run, so none is missed.
static RUNNING: Mutex<Vec<Arc<Running>>> = Mutex::new(Vec::new());

struct Running {
    pid: u32,
    container: Option<ContainerHandle>,
    /// The process groups that are frozen now.
    #[cfg(unix)]
    frozen: Mutex<Vec<u32>>,
    #[cfg(windows)]
    job: Mutex<Option<Job>>,
}

impl Running {
    fn kill(&self) {
        #[cfg(windows)]
        drop(
            self.job
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        #[cfg(unix)]
        {
            procinfo::kill_group(self.pid);
            let frozen = std::mem::take(&mut *self.frozen());
            frozen.into_iter().for_each(procinfo::kill_group);
        }
    }

    fn stop(&self) {
        self.kill();
        if let Some(container) = &self.container {
            remove_container(container);
        }
    }

    #[cfg(unix)]
    fn frozen(&self) -> MutexGuard<'_, Vec<u32>> {
        self.frozen.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Where each foreground command is written down while it runs, and the process it belongs to.
static NOTED: Mutex<Option<(PathBuf, Value)>> = Mutex::new(None);

/// The signal that told this process to stop, or 0.
static TOLD: AtomicI32 = AtomicI32::new(0);

/// How long the commands a stopping process ends may take to clean up, all together.
// 1 s: slugger-mini-ouroboros-4080 2026-12-30, #4791, for git to take its locks away on a busy Mac and leave most of launchd's 5 s to save the last changes; guess
#[cfg(unix)]
const ASKED: Duration = Duration::from_secs(1);

/// While [`stop_foreground`] ends every command, having asked each one already.
#[cfg(unix)]
static STOPPING: AtomicBool = AtomicBool::new(false);

/// Asks each of these groups to end, and waits until they have or [`ASKED`] is over.
#[cfg(unix)]
fn ask_to_end(pids: &[u32]) {
    for pid in pids {
        let _ = procinfo::signal_group(*pid, libc::SIGTERM);
    }
    // A frozen one hears it only now.
    procinfo::thaw(pids);
    let asked = Instant::now();
    while asked.elapsed() < ASKED && pids.iter().any(|pid| procinfo::group_left(*pid)) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn running() -> MutexGuard<'static, Vec<Arc<Running>>> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// From now on writes each foreground command down in `dir` as `owner`'s while it runs, so the
/// process after one that was killed can end what it left ([`stop_left_behind`]).
pub fn note_foreground(dir: PathBuf, owner: Value) {
    let _ = std::fs::create_dir_all(&dir);
    *NOTED.lock().unwrap_or_else(PoisonError::into_inner) = Some((dir, owner));
}

fn note(pid: u32, container: Option<&ContainerHandle>) -> Option<PathBuf> {
    let (dir, owner) = NOTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()?;
    let path = dir.join(format!("{pid}.json"));
    let process = procinfo::inspect(pid).ok().flatten();
    let command = json!({
        "owner": owner,
        "pid": pid,
        "start": process.as_ref().map_or(0, |p| p.saved_token()),
        "start_us": process.and_then(|p| p.start_unix_us),
        "machine_boot": procinfo::boot_session_id(),
        "container": container.map(|c| json!({"runtime": c.runtime, "name": c.name})),
    });
    // Moved into place whole: half a record couldn't say whose command it is.
    let new = path.with_extension("new");
    std::fs::write(&new, command.to_string())
        .and_then(|()| std::fs::rename(&new, &path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&new);
        })
        .ok()?;
    Some(path)
}

/// Starts `launch` once `note` has written its process down. Until then the process only waits,
/// and it ends without running anything if this one dies first: a command that ran before it was
/// written down would be missed by [`stop_left_behind`], and the turn that goes on would repeat
/// it. One that can't be written down (a full disk, or a `ps` that fails) still runs. `launch`
/// can't be started again.
#[cfg(unix)]
fn start_noted(
    launch: &mut Launch,
    note: impl FnOnce(u32, Option<&ContainerHandle>) -> Option<PathBuf> + Send,
) -> std::io::Result<(Child, Foreground)> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let (mut pid, mut tell) = std::io::pipe()?;
    let (wait, mut go) = std::io::pipe()?;
    let parent = std::process::id();
    let (tell_fd, wait_fd, go_fd) = (tell.as_raw_fd(), wait.as_raw_fd(), go.as_raw_fd());
    // SAFETY: the closure runs between fork and exec and only makes direct syscalls, with no
    // allocation and no lock, on descriptors this function keeps open until the process has them.
    #[allow(unsafe_code)]
    unsafe {
        launch.command.pre_exec(move || {
            // The parent's death closes the end it answers on, once this copy is gone.
            libc::close(go_fd);
            let own = libc::getpid().to_ne_bytes();
            if libc::write(tell_fd, own.as_ptr().cast(), own.len()) != own.len() as isize {
                return Err(std::io::Error::last_os_error());
            }
            let mut answer = 0u8;
            loop {
                let mut asked = libc::pollfd {
                    fd: wait_fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // Another process started at the same moment can hold a copy of that end too, so
                // each second this also looks whether its parent is still there.
                let told = libc::poll(&raw mut asked, 1, 1_000) > 0;
                match told.then(|| libc::read(wait_fd, (&raw mut answer).cast(), 1)) {
                    Some(1) => return Ok(()),
                    Some(0) => return Err(std::io::Error::from_raw_os_error(libc::ECANCELED)),
                    _ if libc::getppid() as u32 != parent => {
                        return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
                    }
                    _ => {}
                }
            }
        });
    }
    let container = launch.container.take();
    std::thread::scope(|scope| {
        // `spawn` answers only once the command itself runs, so another thread writes it down.
        let noting = scope.spawn(move || {
            let mut bytes = [0; 4];
            pid.read_exact(&mut bytes).ok()?;
            let pid = u32::from_ne_bytes(bytes);
            if pid == 0 {
                return None;
            }
            let path = note(pid, container.as_ref());
            let command = Arc::new(Running {
                pid,
                container,
                frozen: Mutex::default(),
            });
            // [`stop_foreground`] keeps this lock until the process ends, and then nothing is let go.
            let mut running = running();
            running.push(Arc::clone(&command));
            let _ = go.write_all(&[1]);
            drop(running);
            Some(Foreground(command, path))
        });
        let started = crate::exec::start(&mut launch.command);
        // It may have ended before it told its id. After an id, nobody reads this.
        let _ = tell.write_all(&0u32.to_ne_bytes());
        let foreground = noting.join().ok().flatten();
        let mut child = started?;
        let Some(foreground) = foreground else {
            let _ = child.wait();
            return Err(std::io::ErrorKind::BrokenPipe.into());
        };
        Ok((child, foreground))
    })
}

/// Commands still unresolved must keep their owner's turns from replaying too.
#[derive(Default)]
pub struct LeftBehind {
    pub stopped: usize,
    owners: Vec<Value>,
}

impl LeftBehind {
    pub fn blocks(&self, owner: &Value) -> bool {
        self.owners.iter().any(|saved| {
            saved["boot"].as_str().is_none()
                || saved == owner
                || saved["boot"].as_str() == owner["boot"].as_str()
        })
    }
}

/// How long all leftover containers together may hold up the daemon's start.
// 30s: agent slugger-mini 2026-12-31, ouroboros#4820, three stuck answers; what is left waits for
// the next start; guess
const LEFT_WAIT: Duration = Duration::from_secs(30);

/// Kills each foreground command written down in `dir` whose owner `gone` says has ended, and
/// removes its container. A process is killed only while it is the very one written down. A command
/// stays written down for the next call until its process and its container are known to be gone.
/// Nothing outlives a restart of the machine, and Windows ends a foreground command with its owner,
/// so a saved pid says nothing there.
pub fn stop_left_behind(dir: &Path, gone: impl Fn(&Value) -> bool) -> LeftBehind {
    let last = Instant::now() + LEFT_WAIT;
    let by = || last.min(Instant::now() + RUNTIME_WAIT);
    stop_left_with(
        dir,
        gone,
        procinfo::boot_session_id().as_deref(),
        procinfo::inspect,
        stop_noted,
        |container| {
            if Instant::now() >= last {
                return false;
            }
            remove_container_by(container, by());
            container_running_by(container, by()) == Some(false)
        },
    )
}

fn unix_us(at: std::time::SystemTime) -> Option<u64> {
    let since = at.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_micros()).ok()
}

#[cfg(unix)]
fn stop_noted(pid: u32) -> bool {
    procinfo::signal_group(pid, libc::SIGKILL).is_ok()
}

#[cfg(not(unix))]
fn stop_noted(_pid: u32) -> bool {
    false
}

fn stop_left_with(
    dir: &Path,
    gone: impl Fn(&Value) -> bool,
    machine_boot: Option<&str>,
    inspect: impl Fn(u32) -> std::io::Result<Option<procinfo::ProcInfo>>,
    kill: impl Fn(u32) -> bool,
    end_container: impl Fn(&ContainerHandle) -> bool,
) -> LeftBehind {
    let mut result = LeftBehind::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return result,
        Err(_) => {
            result.owners.push(Value::Null);
            return result;
        }
    };
    for entry in entries {
        let Ok(entry) = entry else {
            result.owners.push(Value::Null);
            continue;
        };
        let path = entry.path();
        // A record still being written is of a command that hasn't been let run.
        if path.extension().is_none_or(|kind| kind != "json") {
            continue;
        }
        let read = std::fs::read_to_string(&path);
        if matches!(&read, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            // Its command ended since the folder was listed.
            continue;
        }
        let written = std::fs::metadata(&path)
            .and_then(|file| file.modified())
            .ok()
            .and_then(unix_us);
        let by_time = |process: &procinfo::ProcInfo| process.matches_written(written?);
        let Some(command) = read
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            // An earlier version could be killed halfway through writing it. Its name still says
            // which process it was, and with that one gone, or its pid another's by now, there is
            // nothing left to wait for.
            let pid = path.file_stem().and_then(|pid| pid.to_str()?.parse().ok());
            let ended = cfg!(windows)
                || pid.is_some_and(|pid| {
                    inspect(pid).is_ok_and(|found| {
                        found.is_none_or(|p| p.zombie || by_time(&p) == Some(false))
                    })
                });
            if !ended || std::fs::remove_file(&path).is_err() {
                result.owners.push(Value::Null);
            }
            continue;
        };
        let noted_boot = command["machine_boot"].as_str();
        if noted_boot.zip(machine_boot).is_some_and(|(a, b)| a != b) {
            // The machine has restarted since, which ended the command and its container.
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let owner = &command["owner"];
        if !gone(owner) {
            result.owners.push(owner.clone());
            continue;
        }
        let pid = command["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
        let same = match pid.map(&inspect) {
            _ if cfg!(windows) => Some(false),
            Some(Ok(Some(process))) if !process.zombie => process
                .matches_start(
                    command["start"].as_u64().unwrap_or(0),
                    command["start_us"].as_u64(),
                    u64::MAX,
                )
                // An earlier version's record names no usable start on a Mac, but it was written
                // as its command started.
                .or_else(|| by_time(&process)),
            Some(Ok(_)) => Some(false),
            Some(Err(_)) | None => None,
        };
        let mut ended = same == Some(false);
        if let (Some(true), Some(pid)) = (same, pid) {
            ended = kill(pid);
            result.stopped += usize::from(ended);
        }
        // After its client, which could still have started it.
        if !command["container"].is_null() {
            let runtime = serde_json::from_value(command["container"]["runtime"].clone());
            let name = command["container"]["name"].as_str();
            ended &= runtime.ok().zip(name).is_some_and(|(runtime, name)| {
                let name = name.to_string();
                end_container(&ContainerHandle { runtime, name })
            });
        }
        if !ended || std::fs::remove_file(&path).is_err() {
            result.owners.push(owner.clone());
        }
    }
    result
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use std::cell::RefCell;

    #[cfg(unix)]
    #[test]
    fn process_identity_leftovers_keep_what_is_not_known_to_be_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("2000000000.json");
        let calls = RefCell::new(Vec::new());
        let process = procinfo::ProcInfo {
            start_token: 42,
            start_unix_us: Some(42),
            zombie: false,
        };
        let record = |native: Value, container: Value| {
            std::fs::write(
                &path,
                json!({
                    "owner": {"boot": "earlier-owner"}, "pid": 2_000_000_000u32, "start": 42,
                    "start_us": native, "container": container,
                })
                .to_string(),
            )
            .unwrap();
        };
        let no_container = |_: &ContainerHandle| -> bool { panic!("it has no container") };
        let removed = std::cell::Cell::new(true);
        let run = |found: Option<procinfo::ProcInfo>| {
            stop_left_with(
                dir.path(),
                |_| true,
                None,
                |_| Ok(found.clone()),
                |_| {
                    calls.borrow_mut().push("kill");
                    true
                },
                |container| {
                    assert_eq!(container.name, "synthetic-container");
                    calls.borrow_mut().push("remove");
                    removed.get()
                },
            )
        };
        record(json!(42), Value::Null);
        assert_eq!(
            stop_left_with(
                dir.path(),
                |_| true,
                None,
                |_| Err(std::io::ErrorKind::PermissionDenied.into()),
                |_| panic!("unchecked pid"),
                no_container,
            )
            .stopped,
            0
        );
        assert!(path.exists());
        let refused = stop_left_with(
            dir.path(),
            |_| true,
            None,
            |_| Ok(Some(process.clone())),
            |_| false,
            no_container,
        );
        assert_eq!(refused.stopped, 0);
        assert!(refused.blocks(&json!({"boot": "earlier-owner"})));
        assert!(path.exists());
        let container = json!({"runtime": "docker", "name": "synthetic-container"});
        let reused = procinfo::ProcInfo {
            start_unix_us: Some(43),
            ..process.clone()
        };
        for (found, asked) in [
            (None, vec!["remove"]),
            (Some(process.clone()), vec!["kill", "remove"]),
            (Some(reused), vec!["remove"]),
        ] {
            removed.set(false);
            record(json!(42), container.clone());
            let result = run(found.clone());
            assert!(result.blocks(&json!({"boot": "earlier-owner"})));
            assert!(!result.blocks(&json!({"boot": "another-owner"})));
            assert!(path.exists(), "a host pid cannot settle its container");
            assert_eq!(calls.take(), asked);
            removed.set(true);
            let result = run(found);
            assert!(!result.blocks(&json!({"boot": "earlier-owner"})));
            assert!(!path.exists(), "its container is gone");
            assert_eq!(calls.take(), asked);
        }
        record(Value::Null, Value::Null);
        assert_eq!(
            run(Some(process.clone())).stopped,
            if cfg!(target_os = "macos") { 0 } else { 1 }
        );
        assert_eq!(path.exists(), cfg!(target_os = "macos"));
        calls.borrow_mut().clear();
        record(json!(42), Value::Null);
        let result = run(Some(process.clone()));
        assert_eq!(result.stopped, 1);
        assert!(!result.blocks(&json!({})));
        assert_eq!(*calls.borrow(), ["kill"]);
        assert!(!path.exists());
        calls.borrow_mut().clear();
        for found in [
            None,
            Some(procinfo::ProcInfo {
                start_unix_us: Some(43),
                ..process.clone()
            }),
        ] {
            record(json!(42), Value::Null);
            assert_eq!(run(found).stopped, 0);
            assert!(!path.exists());
        }
        assert!(calls.borrow().is_empty());

        // Half a record from an earlier version holds turns only while its process may run.
        std::fs::write(&path, "{\"owner\":").unwrap();
        assert!(run(Some(process.clone())).blocks(&json!({"boot": "any"})));
        assert!(path.exists());
        assert!(!run(None).blocks(&json!({"boot": "any"})));
        assert!(!path.exists());
        // One still being written is of a command that never ran.
        std::fs::write(path.with_extension("new"), "{").unwrap();
        assert!(!run(Some(process)).blocks(&json!({"boot": "any"})));
        assert!(calls.borrow().is_empty());
    }

    const LEFT: u32 = 2_000_000_000;

    fn left(dir: &Path, more: Value) -> PathBuf {
        let mut record = json!({
            "owner": {"boot": "earlier-owner"}, "pid": LEFT, "start": 42, "container": null,
        });
        for (key, value) in more.as_object().unwrap() {
            record[key] = value.clone();
        }
        let path = dir.join(format!("{LEFT}.json"));
        std::fs::write(&path, record.to_string()).unwrap();
        path
    }

    /// A process that started this many seconds from now.
    #[cfg(unix)]
    fn started_in(seconds: i64) -> procinfo::ProcInfo {
        let now = unix_us(std::time::SystemTime::now()).unwrap();
        procinfo::ProcInfo {
            start_token: 43,
            start_unix_us: now.checked_add_signed(seconds * 1_000_000),
            zombie: false,
        }
    }

    /// Before records kept the Mac's own start time, one said nothing that a change of time zone
    /// leaves standing, except when it was written.
    #[cfg(target_os = "macos")]
    #[test]
    fn process_identity_settles_an_earlier_versions_leftovers_by_when_they_were_written() {
        let owner = json!({"boot": "earlier-owner"});
        for (started, killed, waits) in [(-10, 1, false), (3_600, 0, false), (20, 0, true)] {
            let dir = tempfile::tempdir().unwrap();
            let path = left(dir.path(), json!({}));
            let result = stop_left_with(
                dir.path(),
                |_| true,
                None,
                |_| Ok(Some(started_in(started))),
                |_| true,
                |_| panic!("it has no container"),
            );
            assert_eq!(result.stopped, killed, "{started}");
            assert_eq!(result.blocks(&owner), waits, "{started}");
            assert_eq!(path.exists(), waits, "{started}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn process_identity_half_a_record_waits_for_no_later_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{LEFT}.json"));
        for (started, waits) in [(-10, true), (3_600, false)] {
            std::fs::write(&path, "{\"owner\":").unwrap();
            let result = stop_left_with(
                dir.path(),
                |_| true,
                None,
                |_| Ok(Some(started_in(started))),
                |_| panic!("its process isn't known"),
                |_| panic!("its container isn't known"),
            );
            for owner in ["one", "another"] {
                assert_eq!(result.blocks(&json!({"boot": owner})), waits, "{started}");
            }
            assert_eq!(path.exists(), waits, "{started}");
        }
    }

    #[test]
    fn a_restart_of_the_machine_ends_every_leftover_and_nothing_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let more = json!({
            "machine_boot": "before",
            "container": {"runtime": "docker", "name": "synthetic-container"},
        });
        let path = left(dir.path(), more.clone());
        let result = stop_left_with(
            dir.path(),
            |_| panic!("no owner outlives it"),
            Some("after"),
            |_| panic!("the pid says nothing"),
            |_| panic!("nothing is killed"),
            |_| panic!("its container was removed as it ended"),
        );
        assert!(!result.blocks(&json!({"boot": "earlier-owner"})));
        assert!(!path.exists());
        // The same start of the machine, or one that can't be named, settles nothing.
        for boot in [Some("before"), None] {
            left(dir.path(), more.clone());
            let result = stop_left_with(
                dir.path(),
                |_| false,
                boot,
                |_| panic!("its owner still runs"),
                |_| panic!("its owner still runs"),
                |_| panic!("its owner still runs"),
            );
            assert!(result.blocks(&json!({"boot": "earlier-owner"})));
            assert!(path.exists());
        }
    }

    /// Windows ends a foreground command with its owner, so whoever has the pid now is another.
    #[cfg(windows)]
    #[test]
    fn a_leftover_whose_pid_another_process_has_holds_nothing_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let live = |_| {
            Ok(Some(procinfo::ProcInfo {
                start_token: 0,
                start_unix_us: None,
                zombie: false,
            }))
        };
        let container = json!({"runtime": "docker", "name": "synthetic-container"});
        for (container, removed) in [
            (Value::Null, true),
            (container.clone(), true),
            (container, false),
        ] {
            let path = left(dir.path(), json!({"start": 0, "container": container}));
            let result = stop_left_with(
                dir.path(),
                |_| true,
                None,
                live,
                |_| panic!("another's process"),
                |_| removed,
            );
            assert_eq!(result.stopped, 0);
            assert_eq!(result.blocks(&json!({"boot": "earlier-owner"})), !removed);
            assert_eq!(path.exists(), !removed);
        }
        let half = dir.path().join("4.json");
        std::fs::remove_file(dir.path().join(format!("{LEFT}.json"))).unwrap();
        std::fs::write(&half, "{").unwrap();
        let result = stop_left_with(dir.path(), |_| true, None, live, |_| false, |_| false);
        assert!(!result.blocks(&json!({"boot": "any"})));
        assert!(!half.exists());
    }
}

/// The groups of a `command` that was written down which still hold a process written down there.
fn groups_left(command: &Value) -> std::io::Result<Vec<u32>> {
    let number = |value: &Value| value.as_u64().and_then(|n| u32::try_from(n).ok());
    let mut groups = Vec::new();
    for process in
        std::iter::once(command).chain(command["frozen"].as_array().into_iter().flatten())
    {
        let Some(pid) = number(&process["pid"]) else {
            continue;
        };
        let group = number(&process["group"]).unwrap_or(pid);
        let found = procinfo::inspect(pid)?;
        // One that has moved on says nothing about who has its old group's number now.
        if found.is_some_and(|p| p.start_token != 0 && process["start"] == p.start_token)
            && (group == pid || procinfo::is_in_group(pid, group))
            && !groups.contains(&group)
        {
            groups.push(group);
        }
    }
    Ok(groups)
}

/// A foreground command, until it is dropped.
pub(crate) struct Foreground(
    Arc<Running>,
    Option<PathBuf>,
    #[cfg(windows)] Option<crate::winjob::Observer>,
);

impl Foreground {
    pub(crate) fn start(
        launch: &mut Launch,
        _cancel: &ouro_core::CancelToken,
        #[cfg(windows)] deadline: std::time::Instant,
    ) -> Result<(Child, Self), SandboxError> {
        #[cfg(windows)]
        {
            Self::start_after(launch, _cancel, deadline, |_| {})
        }
        #[cfg(unix)]
        {
            start_noted(launch, note).map_err(|e| SandboxError::Spawn(e.to_string()))
        }
    }

    #[cfg(windows)]
    fn start_after(
        launch: &mut Launch,
        _cancel: &ouro_core::CancelToken,
        deadline: std::time::Instant,
        prepared: impl FnOnce(&Prepared),
    ) -> Result<(Child, Self), SandboxError> {
        let (suspended, job, observer) =
            crate::windows::prepare_foreground(launch, _cancel, deadline)
                .map_err(|e| SandboxError::Spawn(e.to_string()))?;
        prepared(&suspended);
        // The observer can take time to start. Recheck access while still suspended,
        // before the final cancellation and deadline check at the launch lock.
        let verified = match &suspended {
            Prepared::Confined(child) => child.verify(),
            Prepared::Ordinary(_) => Ok(()),
        };
        // A slow observer must not hold the process-wide shutdown lock.
        let mut running = running();
        if verified.is_err() || _cancel.is_cancelled() || std::time::Instant::now() >= deadline {
            drop(running);
            // No thread has been resumed. Drop both the suspended process and
            // its kill-on-close job before retiring the never-started command.
            drop(suspended);
            drop(job);
            if let Some(observer) = observer {
                observer
                    .abandon_before_resume()
                    .map_err(|e| SandboxError::Spawn(e.to_string()))?;
            }
            if let Err(e) = verified {
                return Err(crate::windows::unavailable(&e.to_string()));
            }
            let reason = if _cancel.is_cancelled() {
                "cancelled before foreground launch"
            } else {
                "command deadline expired before foreground launch"
            };
            return Err(SandboxError::Spawn(reason.into()));
        }
        let child = suspended
            .resume()
            .map_err(|e| SandboxError::Spawn(e.to_string()))?;
        let command = Arc::new(Running {
            pid: child.id(),
            container: launch.container.take(),
            job: Mutex::new(Some(job)),
        });
        running.push(Arc::clone(&command));
        drop(running);
        // Windows ends the command with this process, so nothing is missed in between.
        let path = note(command.pid, command.container.as_ref());
        Ok((child, Self(command, path, observer)))
    }

    /// Close the job before joining the readers: a descendant may still hold a pipe open.
    pub(crate) fn stop(&self) {
        self.0.stop();
    }

    /// Ends what is left of the command once its call is over. When it was `interrupted`, or its
    /// workers still hold its output open, they first get a moment to clean up after themselves.
    /// Call it before the command is reaped, so the group is still its own. `before_kill` runs
    /// once that moment is over, while the group can still be followed to what left it.
    pub(crate) fn end(
        &self,
        interrupted: bool,
        output_open: impl Fn() -> bool,
        before_kill: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        #[cfg(unix)]
        if self.0.container.is_none() {
            // They stay listed until they are killed, in case the daemon is stopped before that.
            let frozen = self.0.frozen().clone();
            if interrupted || output_open() {
                // Asking twice would cut short what it does before it ends.
                let asked = STOPPING.load(Ordering::SeqCst);
                // A refusal counts only if the kill below is refused too: Linux also refuses to
                // signal a root command that has just ended and whose output is still being read.
                if !asked {
                    let _ = procinfo::signal_group(self.0.pid, libc::SIGTERM);
                    // Only once they go on do frozen groups hear it, so each is told before that.
                    for group in frozen.iter().filter(|group| **group != self.0.pid) {
                        let _ = procinfo::signal_group(*group, libc::SIGTERM);
                    }
                }
                procinfo::thaw(&frozen);
                // Tests give a busy runner longer.
                let grace = if cfg!(test) { GRACE * 8 } else { GRACE };
                let deadline = Instant::now() + if asked { ASKED } else { grace };
                while (interrupted || output_open()) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            let left = before_kill();
            let frozen = std::mem::take(&mut *self.0.frozen());
            frozen.into_iter().for_each(procinfo::kill_group);
            return left.and(procinfo::signal_group(self.0.pid, libc::SIGKILL));
        }
        let _ = (interrupted, output_open);
        self.stop();
        before_kill()
    }

    /// Freezes the command where it is, or lets it go on, and says whether it does. Windows
    /// can't: there one that has no container runs on.
    pub(crate) fn freeze(&self, freeze: bool) -> bool {
        if let Some(container) = &self.0.container {
            let verb = if freeze { "pause" } else { "unpause" };
            return crate::exec::on_container(container, verb).is_ok();
        }
        #[cfg(unix)]
        {
            let mut frozen = self.0.frozen();
            procinfo::thaw(&std::mem::take(&mut *frozen));
            if freeze {
                *frozen = procinfo::freeze(self.0.pid, |groups| self.note_frozen(groups));
            }
        }
        cfg!(unix) || !freeze
    }

    /// Writes down each process that is about to be frozen: one in a group of its own would
    /// otherwise stay for good if this process is killed.
    #[cfg(unix)]
    fn note_frozen(&self, processes: &[[u32; 2]]) {
        let Some(path) = &self.1 else { return };
        let noted = std::fs::read_to_string(path).ok();
        let noted = noted.and_then(|text| serde_json::from_str::<Value>(&text).ok());
        let Some(mut noted) = noted else { return };
        let processes = processes.iter().filter_map(|[pid, group]| {
            let start = procinfo::inspect(*pid).ok()??.start_token;
            Some(json!({"pid": pid, "group": group, "start": start}))
        });
        noted["frozen"] = processes.collect();
        // Never half written, which would lose the command itself too.
        let new = path.with_extension("new");
        if std::fs::write(&new, noted.to_string()).is_ok() {
            let _ = std::fs::rename(&new, path);
        }
    }

    #[cfg(windows)]
    pub(crate) fn finish(&mut self) -> Result<(), SandboxError> {
        if let Some(observer) = &mut self.2 {
            observer
                .finish()
                .map_err(|e| SandboxError::Spawn(format!("confirming foreground exit: {e}")))?;
        }
        Ok(())
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        running().retain(|cmd| !Arc::ptr_eq(cmd, &self.0));
        if let Some(noted) = &self.1 {
            let _ = std::fs::remove_file(noted);
        }
    }
}

#[cfg(all(windows, test))]
#[test]
#[allow(clippy::unwrap_used)]
fn windows_cancel_or_deadline_at_the_launch_lock_never_runs_the_command() {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};
    for cancel_at_lock in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let command = crate::CommandSpec::new("cmd", &["/C", "echo ran>marker"], dir.path());
        let cancel = ouro_core::CancelToken::new();
        let deadline = if cancel_at_lock {
            Instant::now() + Duration::from_secs(30)
        } else {
            Instant::now()
        };
        let (prepared, ready) = std::sync::mpsc::channel();
        let held = running();
        let launched = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let result = Foreground::start_after(
                    &mut crate::exec::unsandboxed(&command),
                    &cancel,
                    deadline,
                    |child| {
                        prepared
                            .send(child.as_handle().try_clone_to_owned().unwrap())
                            .unwrap()
                    },
                );
                if let Ok((mut child, foreground)) = result {
                    child.wait().unwrap();
                    foreground.stop();
                    true
                } else {
                    false
                }
            });
            let process = ready.recv_timeout(Duration::from_secs(10)).unwrap();
            if cancel_at_lock {
                cancel.cancel();
            }
            drop(held);
            // SAFETY: this is our exact suspended fixture, pinned across refusal.
            #[allow(unsafe_code)]
            unsafe {
                assert_eq!(
                    WaitForSingleObject(process.as_raw_handle(), 5000),
                    WAIT_OBJECT_0
                );
            }
            worker.join().unwrap()
        });
        assert!(
            !launched && !dir.path().join("marker").exists(),
            "a suspended command ran after admission was revoked"
        );
    }
}

/// Foreground commands are being stopped until this is dropped.
struct Stopping(#[allow(dead_code)] MutexGuard<'static, Vec<Arc<Running>>>);

impl Drop for Stopping {
    fn drop(&mut self) {
        #[cfg(unix)]
        STOPPING.store(false, Ordering::SeqCst);
    }
}

/// Ends every foreground command and all it started, asking them first. Until the answer is
/// dropped, none starts and none that was ended reports back, so hold it until the process ends.
#[must_use]
pub fn stop_foreground() -> impl Sized {
    let running = running();
    #[cfg(unix)]
    {
        STOPPING.store(true, Ordering::SeqCst);
        let plain = running.iter().filter(|c| c.container.is_none());
        let groups = plain.flat_map(|c| {
            let mut groups = c.frozen().clone();
            groups.retain(|group| *group != c.pid);
            groups.push(c.pid);
            groups
        });
        ask_to_end(&groups.collect::<Vec<_>>());
    }
    for command in running.iter() {
        command.kill();
    }
    let containers = running.iter().filter_map(|c| c.container.as_ref());
    run_together(containers.map(container_removal), CONTAINERS_GO_WITHIN);
    Stopping(running)
}

/// Starts all of `commands` before it waits for any, and waits no longer than `within`.
fn run_together(commands: impl Iterator<Item = Command>, within: Duration) {
    let mut left: Vec<_> = commands
        .filter_map(|mut command| crate::exec::start(&mut command).ok())
        .collect();
    let give_up = Instant::now() + within;
    loop {
        left.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        if left.is_empty() || Instant::now() >= give_up {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Has SIGTERM and SIGINT wait for [`stop_if_told`], which a loop must then call. One sent again
/// ends the process at once, and one this process was started to ignore stays ignored.
pub fn watch_for_stop() {
    #[cfg(unix)]
    for signal in [libc::SIGTERM, libc::SIGINT] {
        extern "C" fn told(signal: libc::c_int) {
            TOLD.store(signal, Ordering::SeqCst);
        }
        // SAFETY: both structs are plain C data that may be all zeroes and outlive the calls, and
        // the handler only stores to an atomic, which is safe in a signal handler.
        #[allow(unsafe_code)]
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = told as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESETHAND | libc::SA_RESTART;
            let mut before: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, &action, &mut before);
            if before.sa_sigaction == libc::SIG_IGN {
                libc::sigaction(signal, &before, std::ptr::null_mut());
            }
        }
    }
}

/// Has this process stop as if SIGTERM had come: [`stop_if_told`] does the rest. Where nothing
/// watches for a stop it ends at once, and Windows has no such signal.
pub fn stop_self() {
    #[cfg(unix)]
    // SAFETY: `raise` takes a plain integer.
    #[allow(unsafe_code)]
    unsafe {
        libc::raise(libc::SIGTERM);
    }
}

/// Whether SIGTERM or SIGINT came, so that [`stop_if_told`] ends this process at its next look.
pub fn told_to_stop() -> bool {
    TOLD.load(Ordering::SeqCst) != 0
}

/// Whether it was SIGINT: somebody pressed Ctrl+C, so nothing comes after this process.
pub fn told_by_hand() -> bool {
    #[cfg(unix)]
    return TOLD.load(Ordering::SeqCst) == libc::SIGINT;
    #[cfg(not(unix))]
    false
}

/// Once SIGTERM or SIGINT came: stops the foreground commands, does `last`, then ends the process
/// by that signal, so whoever sent it sees what it asked for.
pub fn stop_if_told(last: impl FnOnce()) {
    let signal = TOLD.load(Ordering::SeqCst);
    if signal != 0 {
        let _stopped = stop_foreground();
        last();
        #[cfg(unix)]
        // SAFETY: `raise` takes a plain integer. The handler is gone, so this ends the process.
        #[allow(unsafe_code)]
        unsafe {
            libc::raise(signal);
        }
    }
}

#[cfg(all(unix, test))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn touch(marker: &Path) -> Launch {
        let marker = marker.to_str().unwrap();
        crate::exec::unsandboxed(&crate::CommandSpec::new(
            "/bin/sh",
            &["-c", "touch \"$0\"", marker],
            "/",
        ))
    }

    #[test]
    fn containers_are_removed_together_and_one_that_hangs_holds_nothing_up() {
        let dir = tempfile::tempdir().unwrap();
        // Ends once `done` holds, and also once this test's folder or process is gone.
        let waits_for = |n: usize, done: &str| {
            let script = format!(
                "touch said-{n}; until [ {done} ] || [ ! -d \"$1\" ] || ! kill -0 \"$0\"; do sleep 0.05; done; touch done-{n}"
            );
            let mut command = Command::new("/bin/sh");
            command.args(["-c", &script, &std::process::id().to_string()]);
            command.arg(dir.path());
            command.current_dir(dir.path());
            command.stdout(Stdio::null()).stderr(Stdio::null());
            command
        };
        // Each ends only once all three have started.
        let all = "-e said-0 ] && [ -e said-1 ] && [ -e said-2";
        run_together((0..3).map(|n| waits_for(n, all)), Duration::from_secs(60));
        for n in 0..3 {
            assert!(dir.path().join(format!("done-{n}")).exists(), "{n}");
        }
        // This one can't end before the answer. It has ended before this test does.
        run_together([waits_for(3, "-e go")].into_iter(), Duration::ZERO);
        let done = dir.path().join("done-3");
        let waited = done.exists();
        std::fs::write(dir.path().join("go"), "").unwrap();
        crate::patience::until("the one that hung ends", || done.exists());
        assert!(!waited);
    }

    #[test]
    fn a_command_does_nothing_until_it_is_written_down() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, noted) = (dir.path().join("ran"), dir.path().join("noted"));
        let mut told = 0;
        let (mut child, foreground) = start_noted(&mut touch(&marker), |pid, _| {
            told = pid;
            assert!(procinfo::is_alive(pid));
            // Far longer than `touch` takes to run when nothing holds it back.
            std::thread::sleep(Duration::from_millis(500));
            assert!(!marker.exists(), "it ran before it was written down");
            std::fs::write(&noted, "").unwrap();
            Some(noted.clone())
        })
        .unwrap();
        assert!(child.wait().unwrap().success());
        assert!(marker.exists() && noted.exists());
        assert_eq!(told, child.id());
        drop(foreground);
        assert!(!noted.exists());
    }

    #[test]
    #[ignore = "run and killed by a_command_whose_daemon_dies_before_writing_it_down_never_runs"]
    fn a_daemon_that_is_writing_a_command_down() {
        let _ = start_noted(
            &mut touch(&std::env::current_dir().unwrap().join("ran")),
            |pid, _| {
                std::fs::write("pid.new", pid.to_string()).unwrap();
                std::fs::rename("pid.new", "pid").unwrap();
                std::thread::sleep(Duration::from_secs(120));
                None
            },
        );
    }

    #[test]
    fn a_command_whose_daemon_dies_before_writing_it_down_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut daemon = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "stop::tests::a_daemon_that_is_writing_a_command_down",
            ])
            .current_dir(dir.path())
            .spawn()
            .unwrap();
        let give_up = Instant::now() + Duration::from_secs(60);
        let pid = loop {
            if let Ok(pid) = std::fs::read_to_string(dir.path().join("pid")) {
                break pid.parse().unwrap();
            }
            assert!(Instant::now() < give_up, "it never started the command");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(procinfo::is_alive(pid));
        daemon.kill().unwrap();
        daemon.wait().unwrap();
        let give_up = Instant::now() + Duration::from_secs(60);
        while procinfo::is_alive(pid) {
            assert!(Instant::now() < give_up, "the command outlived its daemon");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!dir.path().join("ran").exists());
    }

    #[test]
    fn a_frozen_worker_in_a_group_of_its_own_is_ended_after_its_daemon_died() {
        let dir = tempfile::tempdir().unwrap();
        let (notes, ticks) = (dir.path().join("notes"), dir.path().join("ticks"));
        std::fs::create_dir(&notes).unwrap();
        // What ends its launcher tells it to hang up, which it doesn't heed.
        let worker = r#"
            $SIG{HUP} = "IGNORE"; setpgrp(0, 0); $| = 1;
            for (1..1200) { print "$$\n"; select(undef, undef, undef, 0.05); }
        "#;
        let mut launch = crate::exec::unsandboxed(&crate::CommandSpec::new(
            "/bin/sh",
            &[
                "-c",
                "/usr/bin/perl -e \"$1\" > \"$0\" & wait",
                ticks.to_str().unwrap(),
                worker,
            ],
            "/",
        ));
        let (mut child, foreground) = start_noted(&mut launch, |pid, _| {
            let start = procinfo::inspect(pid).unwrap().unwrap().start_token;
            let path = notes.join(format!("{pid}.json"));
            let noted = json!({"owner": 1, "pid": pid, "start": start});
            std::fs::write(&path, noted.to_string()).unwrap();
            Some(path)
        })
        .unwrap();
        let ticked = || std::fs::read_to_string(&ticks).unwrap_or_default();
        let give_up = Instant::now() + Duration::from_secs(30);
        while ticked().lines().count() < 3 && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(foreground.freeze(true));
        let before = ticked();
        std::thread::sleep(Duration::from_millis(500));
        let stood_still = ticked() == before;
        // The launcher is gone before anyone looks, as when the machine is short of memory.
        procinfo::kill_group(child.id());
        child.wait().unwrap();
        let stopped = stop_left_behind(&notes, |_| true);
        let pid = before.lines().next().unwrap().parse().unwrap();
        let give_up = Instant::now() + Duration::from_secs(10);
        while procinfo::is_alive(pid) && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(20));
        }
        let survived = procinfo::is_alive(pid);
        procinfo::kill_group(pid);
        assert!(stood_still, "it ran on while it was frozen");
        assert_eq!(stopped, 1);
        assert!(!survived);
    }

    #[test]
    fn a_command_that_cannot_start_leaves_no_note() {
        let dir = tempfile::tempdir().unwrap();
        let noted = dir.path().join("noted");
        let spec = crate::CommandSpec::new("/no/such/program", &[], "/");
        let failed = start_noted(&mut crate::exec::unsandboxed(&spec), |_, _| {
            std::fs::write(&noted, "").unwrap();
            Some(noted.clone())
        });
        assert!(failed.is_err());
        assert!(!noted.exists());
        let gone = crate::CommandSpec::new("/bin/sh", &["-c", "true"], "/no/such/folder");
        let failed = start_noted(&mut crate::exec::unsandboxed(&gone), |_, _| None);
        assert!(failed.is_err());
    }
}
