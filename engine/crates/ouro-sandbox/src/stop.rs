//! Stopping the foreground commands of a process that ends. Each leads its own process group, so
//! without this it would run on, and a turn that goes on in the next process would repeat its
//! work beside it.

use crate::exec::{ContainerHandle, kill_tree};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The foreground commands running now. Held while one starts, so none is missed.
static RUNNING: Mutex<Vec<(u32, Option<ContainerHandle>)>> = Mutex::new(Vec::new());

/// The signal that told this process to stop, or 0.
static TOLD: AtomicI32 = AtomicI32::new(0);

fn running() -> MutexGuard<'static, Vec<(u32, Option<ContainerHandle>)>> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A foreground command, until it is dropped.
pub(crate) struct Foreground(u32);

impl Foreground {
    /// Starts one with `start`, which answers its process id and container.
    pub(crate) fn start<T, E>(
        start: impl FnOnce() -> Result<T, E>,
        ids: impl FnOnce(&T) -> (u32, Option<ContainerHandle>),
    ) -> Result<(T, Self), E> {
        let mut running = running();
        let started = start()?;
        let (pid, container) = ids(&started);
        running.push((pid, container));
        Ok((started, Self(pid)))
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        running().retain(|(pid, _)| *pid != self.0);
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
