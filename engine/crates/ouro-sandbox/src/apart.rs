//! A command in a process of its own, so that it goes on when the daemon that asked for it ends,
//! and the next one can wait for it. All they share is a folder, which says what was asked and how
//! it stands. Versions before and after this one read it too: give a file another name before what
//! it holds changes.

use crate::probe::Capabilities;
use crate::spec::{CommandSpec, SandboxSpec};
use crate::{RunOutput, Sandbox, note_foreground, procinfo, stop_left_behind};
use ouro_core::{CancelToken, Pause, private_files};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// An [`Asked`].
const ASKED: &str = "asked.json";
/// The process that runs it, by its id and start. Its name is there only once both are in it.
const STARTED: &str = "started.json";
/// Has the command stopped, by being there.
const STOP: &str = "stop";
/// Has the command stand still where it is, for as long as it is there.
const PAUSED: &str = "paused";
/// An [`Ended`].
const ENDED: &str = "ended.json";
/// Where that process notes the command it runs ([`note_foreground`]).
const RUNNING: &str = "running";
/// How long the process of a command nobody waits for may take to end it.
// 3 s: slugger-mini, 2026-12-31, an estimate; it looks every 50 ms, and ending one takes two at most.
const STOPS_WITHIN: Duration = Duration::from_secs(3);
/// The extension of a folder that isn't whole yet.
const NOT_YET: &str = "new";
/// The extension of one whose end has been read, while it is removed.
const READ: &str = "read";
/// The extension of one nobody waits for, until its command has ended.
const GONE: &str = "gone";

/// What to run, and for which call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    /// The key of the turn that made the call.
    pub turn: String,
    pub session: String,
    /// The call's id.
    pub call: String,
    pub spec: SandboxSpec,
    pub command: CommandSpec,
    /// What the daemon found this machine can enforce, so it isn't tried again for each command.
    pub capabilities: Capabilities,
    pub overflow_dir: Option<PathBuf>,
}

/// What came of a command, or why it didn't run.
pub type Ended = std::result::Result<RunOutput, String>;

/// How a command stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stands {
    /// Nothing has taken it up yet.
    Waits,
    Runs,
    Ended(Ended),
    /// Its process is gone and left no end, so nobody knows how far it came.
    Lost,
}

/// A command's folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Apart(PathBuf);

/// The full output is saved as it was, so one nobody reads and scrubs doesn't stay.
fn forget_output(ended: &Ended) {
    if let Ok(RunOutput {
        overflow_artifact: Some(full),
        ..
    }) = ended
    {
        let _ = fs::remove_file(full);
    }
}

fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Whether the process in `started` still runs. One that can't be looked at may.
fn lives(started: &Value) -> bool {
    let pid = started["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
    pid.is_some_and(|pid| match procinfo::inspect_for_others(pid) {
        Ok(found) => found.is_some_and(|p| {
            !p.zombie && (p.start_token == 0 || started["start"] == p.start_token)
        }),
        Err(_) => true,
    })
}

impl Apart {
    /// The command whose folder is `at`.
    pub fn at(at: impl Into<PathBuf>) -> Self {
        Self(at.into())
    }

    pub fn folder(&self) -> &Path {
        &self.0
    }

    /// Asks for a command in the new folder `at`, whose name has no dot. Asking twice in one folder
    /// is asking once.
    pub fn ask(at: &Path, asked: &Asked) -> Result<Self> {
        let part = Self(at.with_extension(NOT_YET));
        if !at.exists() {
            private_files::create_dir(&part.0)?;
            part.put(ASKED, asked)?;
            fs::rename(&part.0, at)?;
        }
        Ok(Self(at.into()))
    }

    /// The commands whose folders are in `dir`.
    pub fn all(dir: &Path) -> Vec<(Self, Asked)> {
        let folders = fs::read_dir(dir).into_iter().flatten().flatten();
        folders
            .map(|folder| folder.path())
            .filter(|folder| folder.extension().is_none())
            .filter_map(|folder| Some((read(&folder.join(ASKED))?, folder)))
            .map(|(asked, folder)| (Self(folder), asked))
            .collect()
    }

    /// Finishes what a process that ended in the middle of [`Self::ask`], [`Self::remove`] or
    /// [`Self::discard`] left in `dir`, and ends each command that this version can't read. Only for
    /// a daemon that has asked for nothing yet.
    pub fn tidy(dir: &Path) {
        for folder in fs::read_dir(dir).into_iter().flatten().flatten() {
            let folder = folder.path();
            if folder.extension().is_some_and(|e| e == GONE) {
                let _ = Self(folder).end();
            } else if folder.extension().is_some() {
                let _ = fs::remove_dir_all(folder);
            } else {
                // One that can't be looked at now may be fine, and its command still wanted.
                let unreadable = match fs::read(folder.join(ASKED)) {
                    Ok(asked) => serde_json::from_slice::<Asked>(&asked).is_err(),
                    Err(e) => e.kind() == ErrorKind::NotFound,
                };
                if unreadable {
                    let _ = Self(folder).discard();
                }
            }
        }
    }

    /// Writes `what` whole or not at all.
    fn put(&self, name: &str, what: &impl Serialize) -> Result<()> {
        let part = self.0.join(format!("{name}.{}", std::process::id()));
        private_files::write(&part, serde_json::to_vec(what)?)?;
        fs::rename(&part, self.0.join(name))
    }

    /// Takes the command up for this process. Of two that try, one does.
    fn take_up(&self) -> Result<bool> {
        let pid = std::process::id();
        let start = procinfo::inspect_for_others(pid)?.map_or(0, |p| p.start_token);
        let mine = self.0.join(format!("{STARTED}.{pid}"));
        private_files::write(&mine, json!({"pid": pid, "start": start}).to_string())?;
        // Linked, not renamed: that fails when the name is taken.
        let taken = fs::hard_link(&mine, self.0.join(STARTED));
        let _ = fs::remove_file(&mine);
        match taken {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            taken => taken.map(|()| true),
        }
    }

    /// Whether the folder is gone from here, so nobody waits for the command.
    fn nobody_waits(&self) -> bool {
        matches!(self.0.join(ASKED).try_exists(), Ok(false))
    }

    /// Whether the command should stop.
    fn told_to_stop(&self) -> bool {
        self.0.join(STOP).exists() || self.nobody_waits()
    }

    /// Has `pause` stand for what the folder says now.
    fn keep_pace(&self, pause: &Pause) {
        match self.0.join(PAUSED).try_exists() {
            Ok(true) => pause.pause(),
            Ok(false) => pause.carry_on(),
            // It can't be looked at now.
            Err(_) => {}
        }
    }

    /// Has the command stand still where it is, or go on. One that hasn't begun waits to.
    pub fn pause(&self, still: bool) -> Result<()> {
        let paused = self.0.join(PAUSED);
        if still {
            return private_files::create_file(&paused);
        }
        match fs::remove_file(paused) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Runs the command in this process, which should do nothing else, unless another took it up.
    pub fn run(&self) -> Result<()> {
        let asked: Asked = read(&self.0.join(ASKED))
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "no command is asked for here"))?;
        if !self.take_up()? {
            return Ok(());
        }
        // Looked at after it was taken up: whoever stops one that waits does it the other way round.
        let ended: Ended = if self.told_to_stop() {
            Err("stopped before it started, so nothing ran".into())
        } else {
            note_foreground(self.0.join(RUNNING), Value::Null);
            let (cancel, over) = (CancelToken::new(), AtomicBool::new(false));
            let pause = Arc::new(Pause::default());
            cancel.heed_pause(&pause);
            // Before it starts too, so one that stood still by then does nothing.
            self.keep_pace(&pause);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !over.load(Ordering::SeqCst) {
                        if self.told_to_stop() {
                            return cancel.cancel();
                        }
                        self.keep_pace(&pause);
                        // 50 ms: slugger-mini, 2026-12-31, an estimate, short for whoever stops it.
                        std::thread::sleep(Duration::from_millis(50));
                    }
                });
                let out = Sandbox::with_capabilities(asked.capabilities).run(
                    &asked.spec,
                    &asked.command,
                    &cancel,
                    asked.overflow_dir.as_deref(),
                );
                over.store(true, Ordering::SeqCst);
                out.map_err(|e| format!("{}: {e}", e.code()))
            })
        };
        if self.nobody_waits() {
            // The note above may have made the folder again.
            forget_output(&ended);
            let _ = fs::remove_dir_all(&self.0);
            return Ok(());
        }
        self.put(ENDED, &ended)
            .inspect_err(|_| forget_output(&ended))
    }

    fn asked_before_boot(&self) -> bool {
        let asked = fs::metadata(self.0.join(ASKED)).and_then(|asked| asked.modified());
        asked.is_ok_and(|asked| procinfo::booted_at().is_some_and(|boot| asked < boot))
    }

    pub fn stands(&self) -> Stands {
        let started = match fs::read(self.0.join(STARTED)) {
            // A machine that lost power may have lost the file with it.
            Err(e) if e.kind() == ErrorKind::NotFound && self.asked_before_boot() => Stands::Lost,
            // Somebody ended it, and its folder went with it. It may have begun before that.
            Err(e) if e.kind() == ErrorKind::NotFound && self.nobody_waits() => Stands::Lost,
            Err(e) if e.kind() == ErrorKind::NotFound => Stands::Waits,
            // It can't be looked at now.
            Err(_) => Stands::Runs,
            Ok(started) => match serde_json::from_slice(&started) {
                Ok(started) if lives(&started) => Stands::Runs,
                _ => Stands::Lost,
            },
        };
        // Read last: a process that is gone by now had written this before.
        read(&self.0.join(ENDED)).map_or(started, Stands::Ended)
    }

    /// Has the command stopped, or never run if nothing has taken it up yet.
    pub fn stop(&self) -> Result<()> {
        private_files::create_file(&self.0.join(STOP))
    }

    /// Ends what a process that is gone, or stuck, left of its command.
    pub fn stop_rest(&self) {
        stop_left_behind(&self.0.join(RUNNING), |_| true);
    }

    /// Moves the folder away, so its process puts nothing more in and sees that nobody waits.
    fn moved(&self, extension: &str) -> Result<Self> {
        let gone = self.0.with_extension(extension);
        fs::rename(&self.0, &gone)?;
        Ok(Self(gone))
    }

    /// Removes the folder of a command whose end has been read.
    pub fn remove(&self) -> Result<()> {
        fs::remove_dir_all(self.moved(READ)?.0)
    }

    /// Ends a command nobody waits for, and removes all it left.
    pub fn discard(&self) -> Result<()> {
        self.moved(GONE)?.end()
    }

    /// Discards every command whose folder is in `dir`, those this version can't read too. Each is
    /// told to stop before any is waited for: they end side by side, and all of them do even when
    /// this process runs under one.
    pub fn discard_all(dir: &Path) {
        let folders = fs::read_dir(dir).into_iter().flatten().flatten();
        let gone = folders.filter_map(|folder| {
            let folder = Self(folder.path());
            match folder.0.extension() {
                None => folder.moved(GONE).ok(),
                Some(e) => (e == GONE).then_some(folder),
            }
        });
        for command in gone.collect::<Vec<_>>() {
            let _ = command.end();
        }
    }

    /// Waits for the end of a command whose folder is moved away, and removes that folder.
    fn end(&self) -> Result<()> {
        // Its process ends it, unless that is stuck.
        let give_up = Instant::now() + STOPS_WITHIN;
        while self.stands() == Stands::Runs && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(10));
        }
        match self.stands() {
            Stands::Ended(ended) => forget_output(&ended),
            _ => self.stop_rest(),
        }
        fs::remove_dir_all(&self.0)
    }
}
