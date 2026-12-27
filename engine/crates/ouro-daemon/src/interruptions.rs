//! One machine's current daemon run and most recent interruption. The descriptor is not
//! evidence of a crash: a normal launchd stop leaves it behind too.

use crate::{Daemon, DaemonError, Result};
use ouro_arc::format_iso8601_utc;
use ouro_core::{Clock, SystemClock, Trust};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

const RECORD: &str = "state/daemon-run.json";
const PANIC: &str = "state/daemon-panic.json";
const LOCK: &str = "state/daemon-running.lock";

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Run {
    id: u64,
    pid: u32,
    started_at_ms: u64,
    panic_at_ms: Option<u64>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Interruption {
    run: Run,
    restarted_at_ms: Option<u64>,
}

impl Interruption {
    fn downtime_ms(self) -> Option<u64> {
        self.restarted_at_ms?.checked_sub(self.run.panic_at_ms?)
    }

    fn summary(self) -> String {
        let stop = match self.run.panic_at_ms {
            Some(at) => format!(
                "The daemon stopped after a panic at {}.",
                format_iso8601_utc(at)
            ),
            None => format!(
                "The daemon started at {} and stopped unexpectedly. Stop time unknown; no reason recorded.",
                format_iso8601_utc(self.run.started_at_ms)
            ),
        };
        let restart = self.restarted_at_ms.map_or_else(
            || "It has not restarted.".into(),
            |at| format!("It restarted at {}.", format_iso8601_utc(at)),
        );
        let duration = match self.downtime_ms() {
            Some(ms) => format!("Downtime: {}.{:03} seconds.", ms / 1000, ms % 1000),
            None => "Downtime unknown.".into(),
        };
        format!("{stop} {restart} {duration}")
    }

    fn status(self) -> Value {
        json!({
            "started_at_ms": self.run.started_at_ms,
            "stopped_at_ms": self.run.panic_at_ms,
            "restarted_at_ms": self.restarted_at_ms,
            "reason": self.run.panic_at_ms.map(|_| "panic"),
            "downtime_ms": self.downtime_ms(),
            "summary": self.summary(),
        })
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct Record {
    active: Option<Run>,
    last: Option<Interruption>,
    seen_panic: Option<u64>,
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid daemon exit evidence")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn save(root: &Path, path: &str, value: &impl Serialize) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(root.join("state"))?;
    serde_json::to_writer(&mut file, value)?;
    file.as_file().sync_all()?;
    file.persist(root.join(path))?;
    Ok(())
}

impl Record {
    fn read(root: &Path) -> io::Result<Self> {
        let mut record = read::<Self>(&root.join(RECORD))?.unwrap_or_default();
        // A panic may interrupt the clean-stop write itself. Only the fatal hook writes
        // this separate note; only the next successful start acknowledges its id.
        if let Some(panic) = read::<Run>(&root.join(PANIC))?
            && Some(panic.id) != record.seen_panic
        {
            record.active = Some(panic);
            record.seen_panic = Some(panic.id);
        }
        Ok(record)
    }
}

fn latest(root: &Path) -> io::Result<Option<Interruption>> {
    // Windows won't let a reader inspect an exclusively locked file. Lock beside the
    // record, not on it, and never create either file for a status request.
    let lock = match File::open(root.join(LOCK)) {
        Ok(lock) => lock,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let stopped = match lock.try_lock_shared() {
        Ok(()) => true,
        Err(std::fs::TryLockError::WouldBlock) => false,
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    };
    let record = Record::read(root)?;
    // During startup the lock can already belong to the replacement, while the
    // record still names the process that died.
    if let Some(run) = record.active
        && (stopped || run.panic_at_ms.is_some() || !ouro_core::turn::is_os_pid_alive(run.pid))
    {
        return Ok(Some(Interruption {
            run,
            restarted_at_ms: None,
        }));
    }
    Ok(record.last)
}

/// Only `up --foreground` owns a process. In-process servers and one-off commands don't
/// install panic hooks, take the run lock or deliver notices.
pub(crate) struct Foreground {
    root: PathBuf,
    lock: File,
    run: Run,
    serving: OnceLock<Record>,
    finished: OnceLock<()>,
}

impl Foreground {
    fn watch(self: &Arc<Self>) {
        let active = Arc::downgrade(self);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if ouro_core::panics::caught() {
                return previous(info);
            }
            // As in end_process_on_panic, abort on any thread, but don't pass a fatal
            // payload, path or thread name to the default stderr reporter.
            if let Some(active) = active.upgrade()
                && active.finished.get().is_none()
            {
                let panic = Run {
                    panic_at_ms: Some(SystemClock.now_ms()),
                    ..active.run
                };
                let message = if save(&active.root, PANIC, &panic).is_ok() {
                    "Daemon panic. See `ouro-v2 status`."
                } else {
                    "Daemon panic. Could not save the exit time in state/."
                };
                let _ = writeln!(io::stderr(), "{message}");
            }
            std::process::abort();
        }));
    }
}

impl Daemon {
    /// Arm fatal reporting before starting workers. Ordinary startup refusals leave
    /// the previous record untouched.
    pub fn watch_for_exit(&mut self) -> io::Result<()> {
        let root = self.bundle().root();
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(LOCK))?;
        // Startup serializes new writers. With a descriptor, refuse a second live
        // daemon; without one, let the outgoing process finish its final sync first.
        if crate::read_descriptor(root).is_some() {
            lock.try_lock_shared()?;
            lock.unlock()?;
        }
        lock.lock()?;
        let foreground = Arc::new(Foreground {
            root: root.to_owned(),
            lock,
            run: Run {
                id: getrandom::u64().map_err(|e| io::Error::other(e.to_string()))?,
                pid: std::process::id(),
                started_at_ms: self.clock().now_ms(),
                panic_at_ms: None,
            },
            serving: OnceLock::new(),
            finished: OnceLock::new(),
        });
        foreground.watch();
        self.foreground = Some(foreground);
        Ok(())
    }

    pub(crate) fn begin_run(&self, started_at_ms: u64) -> Result<()> {
        let Some(foreground) = &self.foreground else {
            return Ok(());
        };
        let problem = |e: io::Error| {
            DaemonError::ControlApi(format!("cannot record the daemon run in {RECORD}: {e}"))
        };
        let mut record = Record::read(&foreground.root).map_err(problem)?;
        if let Some(run) = record.active {
            let interruption = Interruption {
                run,
                restarted_at_ms: Some(started_at_ms),
            };
            // Queue before replacing the marker. Retrying after a failure in between
            // finds the same private one-shot, even if the scheduler already ran it.
            self.wake_agent_as(
                format!("daemon-interruption-{:016x}", run.id),
                Trust::Family,
                "Daemon interruption".into(),
                interruption.summary(),
            )?;
            record.last = Some(interruption);
        }
        record.active = Some(foreground.run);
        save(&foreground.root, RECORD, &record).map_err(problem)?;
        foreground
            .serving
            .set(record)
            .map_err(|_| DaemonError::ControlApi("daemon run already started".into()))
    }

    /// Called after foreground cleanup, or before re-raising a handled stop signal.
    pub fn finish_run(&self) {
        if let Some(active) = &self.foreground {
            active.finished.get_or_init(|| {
                if let Some(record) = active.serving.get()
                    && let Err(e) = save(
                        &active.root,
                        RECORD,
                        &Record {
                            active: None,
                            ..*record
                        },
                    )
                {
                    let _ = writeln!(
                        io::stderr(),
                        "Could not record the daemon exit in {RECORD}: {e}"
                    );
                }
                if let Err(e) = active.lock.unlock() {
                    let _ = writeln!(io::stderr(), "Could not release {LOCK}: {e}");
                }
            });
        }
    }

    pub fn add_last_interruption(&self, status: &mut Value) {
        match latest(self.bundle().root()) {
            Ok(Some(last)) => status["last_interruption"] = last.status(),
            Ok(None) => {}
            Err(e) => {
                status["last_interruption_error"] = json!(format!("Cannot read {RECORD}: {e}"))
            }
        }
    }
}
