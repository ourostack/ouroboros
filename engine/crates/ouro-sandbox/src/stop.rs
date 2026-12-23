//! Stopping the foreground commands of a process that ends. Each leads its own process group, so
//! without this it would run on, and a turn that goes on in the next process would repeat its
//! work beside it.

use crate::SandboxError;
use crate::exec::{ContainerHandle, Launch, Started, kill_tree, remove_container, start};
use crate::procinfo;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The foreground commands running now. Held while one starts, so none is missed.
static RUNNING: Mutex<Vec<(u32, Option<ContainerHandle>)>> = Mutex::new(Vec::new());

/// Where each foreground command is written down while it runs, and the process it belongs to.
static NOTED: Mutex<Option<(PathBuf, Value)>> = Mutex::new(None);

/// The signal that told this process to stop, or 0.
static TOLD: AtomicI32 = AtomicI32::new(0);

fn running() -> MutexGuard<'static, Vec<(u32, Option<ContainerHandle>)>> {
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
    let command = json!({
        "owner": owner,
        "pid": pid,
        "start": procinfo::inspect(pid).map_or(0, |p| p.start_token),
        "container": container.map(|c| json!({"runtime": c.runtime, "name": c.name})),
    });
    std::fs::write(&path, command.to_string()).ok()?;
    Some(path)
}

/// Kills each foreground command written down in `dir` whose owner `gone` says has ended, and
/// answers how many still ran. A process is killed only while it is the very one written down;
/// Windows can't tell, so there none is.
pub fn stop_left_behind(dir: &Path, gone: impl Fn(&Value) -> bool) -> usize {
    let mut stopped = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
        let Ok(command) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if !gone(&command["owner"]) {
            continue;
        }
        let pid = command["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
        let same = |pid: &u32| {
            procinfo::inspect(*pid)
                .is_some_and(|p| p.start_token != 0 && command["start"] == p.start_token)
        };
        if let Some(pid) = pid.filter(same) {
            procinfo::kill_group(pid);
            stopped += 1;
        }
        if let Ok(runtime) = serde_json::from_value(command["container"]["runtime"].clone())
            && let Some(name) = command["container"]["name"].as_str()
        {
            let name = name.to_string();
            remove_container(&ContainerHandle { runtime, name });
        }
        let _ = std::fs::remove_file(entry.path());
    }
    stopped
}

/// A foreground command, until it is dropped.
pub(crate) struct Foreground(u32, Option<PathBuf>);

impl Foreground {
    /// Starts `launch`. The command does nothing before it is written down, so a process killed
    /// at any moment leaves none that the next one can't find.
    pub(crate) fn start(launch: Launch) -> Result<(Started, Self), SandboxError> {
        let mut running = running();
        let container = launch.container.clone();
        let (started, noted) = start_noted(launch, |pid| note(pid, container.as_ref()))?;
        let pid = started.0.id();
        running.push((pid, container));
        Ok((started, Self(pid, noted)))
    }
}

/// Starts `launch` and holds the new process before its command until `note` has its id. If this
/// process ends first, so does that one.
#[cfg(unix)]
fn start_noted(
    mut launch: Launch,
    note: impl FnOnce(u32) -> Option<PathBuf> + Send,
) -> Result<(Started, Option<PathBuf>), SandboxError> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::{net::UnixStream, process::CommandExt};
    let (mut ours, mut theirs) =
        UnixStream::pair().map_err(|e| SandboxError::Spawn(e.to_string()))?;
    let ours_fd = ours.as_raw_fd();
    // SAFETY: between fork and exec this only closes, writes and reads, and allocates nothing.
    // `ours_fd` is open in the new process: `ours` outlives the spawn. The new process drops its
    // copy so that its read ends when this process does.
    #[allow(unsafe_code)]
    unsafe {
        launch.command.pre_exec(move || {
            libc::close(ours_fd);
            theirs.write_all(&std::process::id().to_ne_bytes())?;
            theirs.read_exact(&mut [0])
        });
    }
    // `spawn` returns only once the command runs, so another thread writes it down.
    std::thread::scope(|threads| {
        let noting = threads.spawn(move || {
            let mut pid = [0; 4];
            ours.read_exact(&mut pid).ok()?;
            let noted = note(u32::from_ne_bytes(pid));
            let _ = ours.write_all(&[1]);
            noted
        });
        // This drops `theirs` too, so the thread ends even when no process started.
        let started = start(launch);
        let noted = noting.join().ok().flatten();
        if let (Err(_), Some(noted)) = (&started, &noted) {
            let _ = std::fs::remove_file(noted);
        }
        Ok((started?, noted))
    })
}

/// Windows can't hold it, and nothing there acts on what is written down.
#[cfg(not(unix))]
fn start_noted(
    launch: Launch,
    note: impl FnOnce(u32) -> Option<PathBuf>,
) -> Result<(Started, Option<PathBuf>), SandboxError> {
    let started = start(launch)?;
    let noted = note(started.0.id());
    Ok((started, noted))
}

impl Drop for Foreground {
    fn drop(&mut self) {
        running().retain(|(pid, _)| *pid != self.0);
        if let Some(noted) = &self.1 {
            let _ = std::fs::remove_file(noted);
        }
    }
}

/// Kills every foreground command and all it started. Until the answer is dropped, none starts
/// and none that was killed reports back, so hold it until the process ends.
#[must_use]
pub fn stop_foreground() -> impl Sized {
    let running = running();
    for (pid, container) in running.iter() {
        kill_tree(*pid, container.as_ref());
    }
    running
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

/// Once SIGTERM or SIGINT came: stops the foreground commands, then ends the process by that
/// signal, so whoever sent it sees what it asked for.
pub fn stop_if_told() {
    let signal = TOLD.load(Ordering::SeqCst);
    if signal != 0 {
        let _stopped = stop_foreground();
        #[cfg(unix)]
        // SAFETY: `raise` takes a plain integer. The handler is gone, so this ends the process.
        #[allow(unsafe_code)]
        unsafe {
            libc::raise(signal);
        }
    }
}
