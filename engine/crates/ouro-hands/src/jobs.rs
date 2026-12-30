//! Background jobs that survive daemon restarts. Every job is registered in the `ouro-arc`
//! SQLite WAL (pid, process group, start-time token, log path) before this call returns, and
//! its process leads its own group, so a restarted daemon re-attaches to live jobs, finalizes
//! the ones that finished while it was down and marks only genuinely vanished ones `dead`.

use ouro_arc::{ArcError, ArcStore, JobRecord, JobStatus, NewJob};
use ouro_core::{OsRng, random_hex};
use ouro_sandbox::{
    BackendKind, CommandSpec, ContainerHandle, ContainerRuntime, Detached, ProcInfo, Sandbox,
    SandboxError, SandboxSpec, booted_at, ended_by_signal, holds_open, kill_tree, open_plain,
};
#[cfg(not(windows))]
use ouro_sandbox::{inspect_process, members};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error("job registry: {0}")]
    Registry(String),
    #[error("unknown job `{0}`")]
    Unknown(String),
    #[error("job `{0}` runs on another of your machines ({1}); stop it there")]
    Elsewhere(String, String),
    #[error(
        "the command is too long for Windows' `cmd` ({0} characters of at most {most}): put it in a script file and run that",
        most = MOST_FOR_CMD
    )]
    TooLong(usize),
    #[error("job files: {0}")]
    Io(String),
    #[error("job `{0}` wasn't stopped: its process couldn't be checked just now ({1}). Try again.")]
    Unchecked(String, std::io::Error),
    #[error("job `{0}` ended, but something it may have started still runs (process {1}): {2}")]
    LeftRunning(String, String, &'static str),
}

impl From<ArcError> for JobError {
    fn from(e: ArcError) -> Self {
        JobError::Registry(e.to_string())
    }
}

/// What confined a command, from its backend (`seatbelt`) or a job's recorded profile
/// (`seatbelt:workspace`), for the `sandbox` field of what the agent reads.
pub(crate) fn mode(profile: &str) -> String {
    match profile.split(':').next().unwrap_or(profile) {
        "none" => "none: ran like the owner's own terminal (Family trust)".into(),
        backend => format!("{backend}: workspace files only, no network"),
    }
}

/// What a look at a pid found: its process, none, or an error when the look itself failed.
type Look = std::io::Result<Option<ProcInfo>>;

/// The jobs a thread of this process waits on. That thread records how each ends, so a look that
/// comes just after the end must not call it dead first.
static WAITED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn waited() -> MutexGuard<'static, Option<HashSet<String>>> {
    WAITED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn waits_here(id: &str) -> bool {
    waited().as_ref().is_some_and(|ids| ids.contains(id))
}

/// How long a kill gives the thread that waits on a job to record that it had just ended.
// 1s: agent slugger-mini 2026-12-29, ouroboros#4762, the thread only has to save one row; guess
const RECORD_WAIT: Duration = Duration::from_secs(1);

/// How long what an ended job left running gets to be gone after it is killed.
// 1s: agent slugger-mini 2026-12-29, ouroboros#5188, a killed process ends in milliseconds; guess
const END_WAIT: Duration = Duration::from_secs(1);

/// How long what a Windows job's command started gets to end by itself after it, as a console does,
/// before it counts as left running.
// 300ms: agent slugger-mini 2026-12-30, ouroboros#5345, a closing process takes milliseconds; guess
const SETTLE: Duration = Duration::from_millis(300);

/// The longest command `cmd` runs in the background, counted as it is written into its line.
// 8,100: agent slugger-mini 2026-12-30, ouroboros#5345. `cmd` takes 8,191 characters a line, says
// Microsoft, and drops a longer variable without a word; the rest is for what goes round it. Sure
const MOST_FOR_CMD: usize = 8_100;

/// Whether an exit code is one a shell gives for a command that a signal ended, which then can leave
/// what it started just as the shell can.
///
/// Windows has no such codes. These are what `taskkill`, `Stop-Process`, Ctrl-C and a shutdown leave,
/// and a command can give the first itself, so what it left running has to say the rest.
fn signalled(code: i32) -> bool {
    if cfg!(windows) {
        const CTRL_C: i32 = 0xC000_013A_u32.cast_signed();
        const SHUTDOWN: i32 = 0x4001_0004;
        return matches!(code, 1 | -1 | CTRL_C | SHUTDOWN);
    }
    (129..=192).contains(&code)
}

/// The name a job's container has, and on Windows its job object.
fn object_name(id: &str) -> String {
    format!("ouro-{id}")
}

/// Windows tells a process from a later one with its id by when it was created. Only jobs ask for
/// that: other records of a process were saved without it.
#[cfg(windows)]
fn inspect_process(pid: u32) -> Look {
    let found = ouro_sandbox::inspect_process(pid)?;
    Ok(found.map(|info| ProcInfo {
        start_token: ouro_sandbox::created_at(pid).unwrap_or(0),
        ..info
    }))
}

/// What still runs of job `id`, whose first process was `first`, and whether that is surely the
/// job's.
#[cfg(not(windows))]
fn left_of(_: &str, first: u32, _: u64) -> std::io::Result<(Vec<u32>, bool)> {
    Ok((members(first)?, false))
}

#[cfg(windows)]
fn left_of(id: &str, first: u32, started: u64) -> std::io::Result<(Vec<u32>, bool)> {
    match ouro_sandbox::named_members(&object_name(id))? {
        Some(left) => Ok((left, true)),
        None => Ok((ouro_sandbox::may_be_left(first, started)?, false)),
    }
}

/// Ends what [`left_of`] found and is known to be the job's.
#[cfg(not(windows))]
fn end_left(_: &str, first: u32) {
    kill_tree(first, None);
}

/// By the job's name alone: once the first process is gone, another can have its id.
#[cfg(windows)]
fn end_left(id: &str, _: u32) {
    let _ = ouro_sandbox::end_named(&object_name(id));
}

/// Ends what still runs of the job process `first` started, and says whether anything did, or may
/// have where that can't be seen. Only for a `first` known to be the job's.
fn end_rest(id: &str, first: u32, started: u64) -> bool {
    let settled = Instant::now() + SETTLE;
    let until = settled + END_WAIT;
    let mut any = false;
    loop {
        match left_of(id, first, started) {
            Ok((left, _)) if left.is_empty() => return any,
            Err(_) => return true,
            Ok(_) if cfg!(windows) && Instant::now() < settled => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Ok(_) if Instant::now() >= until => return true,
            Ok(_) => end_left(id, first),
        }
        any = true;
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn no_longer_waits(id: &str) {
    if let Some(ids) = waited().as_mut() {
        ids.remove(id);
    }
}

pub struct JobManager {
    store: Arc<ArcStore>,
    sandbox: Arc<Sandbox>,
    dir: PathBuf,
}

/// What an [`action_key`](ouro_core::ToolContext::action_key) starts with when the rest names the
/// job a `shell` call is to start, for a caller that must find the job again if it is cut off.
pub const START_AS: &str = "start-job:";

/// The registry column is a signed 64-bit integer, so the token keeps 63 bits.
fn token(raw: u64) -> u64 {
    raw & (i64::MAX as u64)
}

fn exit_file(dir: &Path, id: &str) -> PathBuf {
    dir.join(id).join("exit")
}

/// Notes that a job was cut off: its shell was lost, or what its command started was still there
/// after a signal ended that. Its exit code alone can't say so.
fn note_cut_off(dir: &Path, id: &str) {
    let _ = std::fs::write(dir.join(id).join("cut-off"), "");
}

fn read_exit(dir: &Path, id: &str) -> Option<i32> {
    // The command may write this file too, so no more of it is read than an exit code takes.
    let file = open_plain(&exit_file(dir, id)).ok()?;
    let code = std::io::read_to_string(file.take(16)).ok()?;
    code.trim().parse().ok()
}

/// The container a job runs in, recovered from its recorded backend, so a restarted daemon can
/// still remove it.
fn container_of(job: &JobRecord) -> Option<ContainerHandle> {
    let runtime = match job.sandbox_profile.split(':').next()? {
        "container-docker" => ContainerRuntime::Docker,
        "container-podman" => ContainerRuntime::Podman,
        _ => return None,
    };
    Some(ContainerHandle {
        runtime,
        name: object_name(&job.job_id),
    })
}

/// `text` as Rust writes it into a Windows command line, which is how a foreground command gets it.
fn as_argument(text: &str) -> String {
    let quoted = text.is_empty() || text.contains([' ', '\t']);
    let mut out = String::from(if quoted { "\"" } else { "" });
    let mut slashes = 0;
    for c in text.chars() {
        if c == '\\' {
            slashes += 1;
        } else {
            if c == '"' {
                out.extend(std::iter::repeat_n('\\', slashes + 1));
            }
            slashes = 0;
        }
        out.push(c);
    }
    if quoted {
        out.extend(std::iter::repeat_n('\\', slashes));
        out.push('"');
    }
    out
}

impl JobManager {
    /// `dir` holds one folder per job (log and exit-code files); keep it under agent state.
    pub fn new(store: Arc<ArcStore>, sandbox: Arc<Sandbox>, dir: impl Into<PathBuf>) -> Self {
        Self {
            store,
            sandbox,
            dir: dir.into(),
        }
    }

    /// The store the jobs are registered in.
    pub fn store(&self) -> &ArcStore {
        &self.store
    }

    /// Another machine's job runs until that machine says otherwise: its pid means nothing here.
    /// One whose process can't be looked at runs until a look says otherwise.
    fn alive(&self, inspect: impl Fn(u32) -> Look) -> impl Fn(&JobRecord) -> bool {
        let elsewhere = self.store.elsewhere();
        move |job| {
            elsewhere(job.machine_id.as_deref())
                || inspect(job.pid).map_or(true, |found| {
                    found.is_some_and(|info| {
                        !info.zombie
                            && (job.start_time_ns == 0
                                // Windows lets nobody ask this one when it was created.
                                || (cfg!(windows) && info.start_token == 0 && self.this_boot(job))
                                || token(info.start_token) == job.start_time_ns)
                    })
                })
        }
    }

    /// Re-attaches after a restart. Live jobs stay `running`; finished ones take their recorded
    /// exit code; the rest become `dead`. Returns the ids marked dead.
    pub fn reconcile(&self) -> Result<Vec<String>, JobError> {
        self.reconcile_with(inspect_process)
    }

    fn reconcile_with(&self, inspect: impl Fn(u32) -> Look) -> Result<Vec<String>, JobError> {
        for job in self.store.list_jobs(Some(JobStatus::Killed))? {
            // One that can't be looked at now is tried again when its watch next stops it.
            let _ = self.finish_kill(&job, &inspect);
        }
        let alive = self.alive(inspect);
        let mut missing = HashMap::new();
        for job in self.store.list_jobs(Some(JobStatus::Running))? {
            if !waits_here(&job.job_id) && !alive(&job) && !self.finalize(&job)? {
                missing.insert(job.job_id, job.generation);
            }
        }
        if missing.is_empty() {
            return Ok(Vec::new());
        }
        // One write transaction, with no process checks under the lock. Jobs added or
        // changed since the scan weren't the ones we saw vanish.
        Ok(self
            .store
            .mark_orphans_dead(&|job| missing.get(&job.job_id) != Some(&job.generation))?)
    }

    /// Stops what a kill left running: the daemon can end after recording it and before the
    /// process is stopped. Only a process known by its start time is touched, and only when the
    /// machine hasn't restarted since: Linux counts that time from the restart.
    fn finish_kill(&self, job: &JobRecord, inspect: impl Fn(u32) -> Look) -> Result<(), JobError> {
        if job.start_time_ns == 0
            || !self.this_boot(job)
            || self.store.elsewhere()(job.machine_id.as_deref())
        {
            return Ok(());
        }
        let found = inspect(job.pid).map_err(|e| JobError::Unchecked(job.job_id.clone(), e))?;
        if found.is_some_and(|p| !p.zombie && token(p.start_token) == job.start_time_ns) {
            kill_tree(job.pid, container_of(job).as_ref());
        }
        Ok(())
    }

    /// Whether the machine has run ever since the job was started.
    fn this_boot(&self, job: &JobRecord) -> bool {
        std::fs::metadata(exit_file(&self.dir, &job.job_id))
            .and_then(|file| file.modified())
            .is_ok_and(|made| booted_at().is_none_or(|boot| made >= boot))
    }

    /// A recorded exit or a concurrent update rules out marking this generation dead.
    fn finalize(&self, job: &JobRecord) -> Result<bool, JobError> {
        let Some(code) = read_exit(&self.dir, &job.job_id) else {
            return Ok(false);
        };
        match self
            .store
            .set_job_status(&job.job_id, job.generation, JobStatus::Exited, Some(code))
        {
            Ok(_) | Err(ArcError::Conflict { .. }) => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    /// Foreground commands and jobs get the same child-only environment. A job's outer
    /// shell also records its exit code so a restarted daemon can recover it. A held one runs
    /// nothing until it reads a line, and nothing at all if this process ends first.
    pub(crate) fn shell_command(
        &self,
        session: &str,
        command: &str,
        cwd: &Path,
        exit: Option<(&Path, bool)>,
    ) -> Result<CommandSpec, JobError> {
        // Only the agent's command gets normal checkout modes. The job's outer shell
        // keeps the daemon's mask when it writes the exit file.
        const RUN: &str = r#"umask 022 && exec /bin/sh -c "$1""#;
        // Descriptor 9 keeps the job's log open in whatever the command starts, also where its
        // output goes elsewhere: `end_left_behind` knows the job's processes by it.
        let mut cmd = if let (true, Some((exit, true))) = (cfg!(windows), exit) {
            // `!` puts each value in after the line was read, so nothing in it is read as `cmd`'s.
            const HELD: &str = "set /p OURO_GO=&&(!ComSpec! /C !OURO_JOB_COMMAND!<nul\
                                &set OURO_JOB_CODE=!ERRORLEVEL!\
                                &>!OURO_JOB_EXIT! echo !OURO_JOB_CODE!&exit !OURO_JOB_CODE!)";
            let command = as_argument(command);
            let long = command.encode_utf16().count();
            if long > MOST_FOR_CMD {
                return Err(JobError::TooLong(long));
            }
            let mut cmd = CommandSpec::new("cmd", &["/D", "/V:ON", "/C", HELD], cwd);
            let exit = exit.to_string_lossy().into_owned();
            cmd.env.push(("OURO_JOB_COMMAND".into(), command));
            cmd.env.push(("OURO_JOB_EXIT".into(), exit));
            cmd
        } else if cfg!(windows) {
            CommandSpec::new("cmd", &["/C", command], cwd)
        } else if let Some((exit, held)) = exit {
            let hold = if held { "read -r go || exit; " } else { "" };
            CommandSpec::new(
                "/bin/sh",
                &[
                    "-c",
                    &format!(r#"{hold}({RUN}) </dev/null 9>&1; printf '%s' "$?" > "$2""#),
                    "ouro-job",
                    command,
                    &exit.to_string_lossy(),
                ],
                cwd,
            )
        } else {
            CommandSpec::new("/bin/sh", &["-c", RUN, "ouro-shell", command], cwd)
        };
        let id = self.store.shell_session_id(session)?;
        cmd.env.push(("OURO_SESSION_ID".into(), id));
        cmd.held = exit.is_some_and(|(_, held)| held);
        Ok(cmd)
    }

    /// Starts `command` in the background under `spec` and returns its job id. Of the job's
    /// folder it may write only the exit file: the daemon opens the log for it, and reads it back.
    /// Linux opens the log again for `> /dev/stderr`, and there a command can write it, not replace it.
    pub fn start(
        &self,
        spec: &SandboxSpec,
        command: &str,
        cwd: &Path,
        session: &str,
    ) -> Result<String, JobError> {
        self.start_as(None, false, spec, command, cwd, session)
    }

    /// [`Self::start`] for a job whose id was `planned`. One already recorded isn't started again.
    /// A `watched` one that loses its shell leaves nothing running, as its watch starts it again.
    pub(crate) fn start_as(
        &self,
        planned: Option<&str>,
        watched: bool,
        spec: &SandboxSpec,
        command: &str,
        cwd: &Path,
        session: &str,
    ) -> Result<String, JobError> {
        let id = match planned {
            Some(id) if self.store.get_job(id)?.is_some() => return Ok(id.into()),
            Some(id) => id.into(),
            None => format!("job-{}", random_hex(&OsRng, 6)),
        };
        let job_dir = self.dir.join(&id);
        ouro_core::private_files::create_dir(&self.dir).map_err(|e| JobError::Io(e.to_string()))?;
        let log = job_dir.join("out.log");
        let exit = exit_file(&self.dir, &id);
        // A watch may try this again every minute.
        let undo = || {
            let _ = std::fs::remove_dir_all(&job_dir);
        };
        // A start under this id may have been cut off before it was recorded.
        undo();
        std::fs::create_dir_all(&job_dir).map_err(|e| JobError::Io(e.to_string()))?;
        let mut spec = spec.clone();
        for (file, writes) in [(&exit, true), (&log, cfg!(target_os = "linux"))] {
            ouro_core::private_files::create_file(file).map_err(|e| {
                undo();
                JobError::Io(e.to_string())
            })?;
            if writes {
                spec = spec.writes(file);
            }
        }
        // `docker run` gives its command no input to read, so a container isn't held.
        let contained = !spec.unsandboxed
            && matches!(
                self.sandbox.select(&spec),
                Ok(found) if matches!(found.backend, BackendKind::Container { .. })
            );
        let mut cmd = self
            .shell_command(session, command, cwd, Some((&exit, !contained)))
            .inspect_err(|_| undo())?;
        cmd.container_name = Some(object_name(&id));
        // Its thread is made first: a job nobody could wait on is never started.
        let (started, starts) = mpsc::channel::<(Detached, u64)>();
        let store = Arc::clone(&self.store);
        let dir = self.dir.clone();
        let job_id = id.clone();
        std::thread::Builder::new()
            .spawn(move || {
                let Ok((mut detached, token)) = starts.recv() else {
                    return;
                };
                // A shell notes how its command ended, unless a signal ended the shell first. A watch
                // can start its command again, so what is left of this copy is ended here, before
                // the shell's id is free. Of any other job it runs on: nothing takes its place.
                if watched {
                    let by_signal = ended_by_signal(&detached.child); // waits for the shell to end
                    let noted = read_exit(&dir, &job_id);
                    // A container notes no code on Windows, so there a missing one says nothing.
                    let notes = !(cfg!(windows) && contained);
                    let lost = by_signal && noted.is_none() && notes;
                    if lost {
                        kill_tree(detached.pid, detached.container.as_ref());
                    }
                    let left = (lost || noted.is_some_and(signalled))
                        && end_rest(&job_id, detached.pid, token);
                    if lost || left {
                        note_cut_off(&dir, &job_id);
                    }
                }
                let status = detached.child.wait().ok();
                // While this is open the job's name lasts, so a later stop finds all that is left of a
                // job that lost its shell, also what didn't inherit the name. It stays open for good.
                #[cfg(windows)]
                if !watched
                    && read_exit(&dir, &job_id).is_none_or(signalled)
                    && left_of(&job_id, detached.pid, token).is_ok_and(|(left, _)| !left.is_empty())
                {
                    std::mem::forget(detached.job.take());
                }
                let code =
                    read_exit(&dir, &job_id).or_else(|| status.and_then(ouro_sandbox::exit_code));
                if let Ok(Some(job)) = store.get_job(&job_id)
                    && job.status == JobStatus::Running
                {
                    let _ = store.set_job_status(&job_id, job.generation, JobStatus::Exited, code);
                }
                no_longer_waits(&job_id);
            })
            .map_err(|e| {
                undo();
                JobError::Io(e.to_string())
            })?;
        let mut detached = self
            .sandbox
            .spawn_detached(&spec, &cmd, &log)
            .inspect_err(|_| undo())?;
        let found = inspect_process(detached.pid).ok().flatten();
        let token = found.map_or(0, |i| token(i.start_token));
        waited().get_or_insert_default().insert(id.clone());
        let registered = self.store.register_job(&NewJob {
            job_id: id.clone(),
            pid: detached.pid,
            pgid: Some(detached.pgid),
            start_time_ns: token,
            command: command.to_string(),
            sandbox_profile: format!("{}:{}", detached.backend.name(), spec.profile),
            log_path: log.to_string_lossy().into_owned(),
        });
        if let Err(e) = registered {
            kill_tree(detached.pid, detached.container.as_ref());
            let _ = detached.child.wait();
            no_longer_waits(&id);
            undo();
            return Err(e.into());
        }
        // Recorded, so the command may run: whoever comes next can find it.
        if let Some(mut held) = detached.child.stdin.take() {
            let _ = held.write_all(b"go\n");
        }
        let _ = started.send((detached, token));
        Ok(id)
    }

    /// The job's record, refreshed first when it claims to run but the process is gone.
    pub fn status(&self, id: &str) -> Result<JobRecord, JobError> {
        if waits_here(id) {
            return self.recorded(id);
        }
        self.status_with(id, inspect_process)
    }

    fn recorded(&self, id: &str) -> Result<JobRecord, JobError> {
        let job = self.store.get_job(id)?;
        job.ok_or_else(|| JobError::Unknown(id.into()))
    }

    fn status_with(&self, id: &str, inspect: impl Fn(u32) -> Look) -> Result<JobRecord, JobError> {
        let mut job = self.recorded(id)?;
        let alive = self.alive(inspect);
        if job.status == JobStatus::Running && !alive(&job) {
            let _ = self.finalize(&job);
            self.store
                .mark_orphans_dead(&|j| j.job_id != id || alive(j))?;
            job = self.recorded(id)?;
        }
        Ok(job)
    }

    /// Whether the machine's restart ended the job: a signal did, before the machine last started.
    /// A shutdown signals every process, and a job's shell can note its command's end before it
    /// is stopped itself, which reads like an end of the command's own.
    pub fn ended_by_restart(&self, job: &JobRecord) -> bool {
        job.status == JobStatus::Exited
            && job.exit_code.is_some_and(|code| code > 128)
            && read_exit(&self.dir, &job.job_id).is_some()
            && std::fs::metadata(exit_file(&self.dir, &job.job_id))
                .and_then(|file| file.modified())
                .is_ok_and(|ended| booted_at().is_some_and(|boot| ended < boot))
    }

    /// Whether the job was cut off, by what [`note_cut_off`] noted, so its exit code is no end of
    /// its command's own.
    pub fn was_cut_off(&self, job: &JobRecord) -> bool {
        self.dir.join(&job.job_id).join("cut-off").exists()
    }

    pub fn list(&self) -> Result<Vec<JobRecord>, JobError> {
        Ok(self.store.list_jobs(None)?)
    }

    /// [`Self::kill`], where someone is told the outcome: an error also when something the job may
    /// have started still runs.
    pub fn stop(&self, id: &str) -> Result<JobRecord, JobError> {
        let job = self.kill(id)?;
        self.end_left_behind(&job)?;
        Ok(job)
    }

    /// Kills the whole process tree and records `killed`; a finished job is left as it ended, but
    /// what still runs of one that only lost its shell is ended. A process that can't be looked at
    /// may be another by now, so it isn't touched.
    pub fn kill(&self, id: &str) -> Result<JobRecord, JobError> {
        self.kill_with(id, inspect_process)
    }

    fn kill_with(&self, id: &str, inspect: impl Fn(u32) -> Look) -> Result<JobRecord, JobError> {
        let job = self.recorded(id)?;
        if job.status == JobStatus::Killed {
            self.finish_kill(&job, &inspect)?;
            return Ok(job);
        }
        if job.status != JobStatus::Running {
            return self.kill_left_behind(job, inspect);
        }
        if let Some(machine) = job.machine_id.as_deref()
            && self.store.elsewhere()(Some(machine))
        {
            return Err(JobError::Elsewhere(id.into(), machine.into()));
        }
        let seen = inspect(job.pid).map_err(|e| JobError::Unchecked(id.into(), e))?;
        if seen.as_ref().is_none_or(|process| process.zombie) {
            let until = Instant::now() + RECORD_WAIT;
            while waits_here(id) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let job = self.status_with(id, |_| Ok(seen.clone()))?;
        if job.status != JobStatus::Running {
            return self.kill_left_behind(job, inspect);
        }
        // Record first so the monitor thread cannot relabel the death as an ordinary exit.
        let _ = self
            .store
            .set_job_status(id, job.generation, JobStatus::Killed, None);
        // The job's name goes with its last process that has it open, so it is used first.
        #[cfg(windows)]
        end_left(id, job.pid);
        kill_tree(job.pid, container_of(&job).as_ref());
        end_rest(id, job.pid, job.start_time_ns);
        self.status(id)
    }

    /// What can't be told from another program's is left alone, and that is no error here: a watch
    /// would try again at every scan.
    fn kill_left_behind(
        &self,
        job: JobRecord,
        inspect: impl Fn(u32) -> Look,
    ) -> Result<JobRecord, JobError> {
        match self.end_left_with(&job, inspect) {
            Err(e @ JobError::Unchecked(..)) => Err(e),
            _ => Ok(job),
        }
    }

    /// Ends what still runs of a job that was killed or cut off, and says whether there was
    /// anything. An error means a copy of its command may still run.
    pub fn end_left_behind(&self, job: &JobRecord) -> Result<bool, JobError> {
        self.end_left_with(job, inspect_process)
    }

    /// On Unix the first process's id isn't used again while its session or group has a process, but
    /// can be once it has none. So those are ended only when known to be the job's: by the first process
    /// itself, or by one that holds the job's log open.
    fn end_left_with(
        &self,
        job: &JobRecord,
        inspect: impl Fn(u32) -> Look,
    ) -> Result<bool, JobError> {
        let ended_early = match job.status {
            JobStatus::Running => false,
            JobStatus::Killed => true,
            JobStatus::Dead => read_exit(&self.dir, &job.job_id).is_none(),
            // Windows ends a process with any code, so there a shell that noted none was lost.
            JobStatus::Exited => {
                job.exit_code.is_some_and(signalled)
                    || (cfg!(windows) && read_exit(&self.dir, &job.job_id).is_none())
            }
        };
        if !ended_early || !self.this_boot(job) || self.store.elsewhere()(job.machine_id.as_deref())
        {
            return Ok(false);
        }
        let unchecked = |e| JobError::Unchecked(job.job_id.clone(), e);
        let mut first = inspect(job.pid).map_err(unchecked)?;
        if first
            .as_ref()
            .is_some_and(|p| token(p.start_token) != job.start_time_ns)
        {
            if !cfg!(windows) {
                return Ok(false); // another process has the id, so nothing of the job is left
            }
            first = None; // here an id is free as soon as its own process is gone
        }
        let until = Instant::now() + END_WAIT;
        let (mut known, mut ended) = (first.is_some(), false);
        loop {
            let (left, ours) =
                left_of(&job.job_id, job.pid, job.start_time_ns).map_err(unchecked)?;
            if left.is_empty() {
                return Ok(ended);
            }
            note_cut_off(&self.dir, &job.job_id);
            known = known || ours || left.iter().any(|p| holds_open(*p, job.log_path.as_ref()));
            let why = if !known {
                "it can't be told from another program's, so it was left alone"
            } else if Instant::now() >= until {
                "it was told to end and hasn't"
            } else {
                end_left(&job.job_id, job.pid);
                ended = true;
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            let left: Vec<_> = left.iter().map(u32::to_string).collect();
            let left = left.join(", ");
            return Err(JobError::LeftRunning(job.job_id.clone(), left, why));
        }
    }

    /// The last `max_bytes` of the job's log without loading the full file into memory.
    pub fn log_tail(&self, job: &JobRecord, max_bytes: usize) -> String {
        use std::io::{Read, Seek, SeekFrom};
        if max_bytes == 0 {
            return String::new();
        }
        let Ok(mut file) = open_plain(job.log_path.as_ref()) else {
            return String::new();
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(max_bytes as u64);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return String::new();
        }
        let mut buf = Vec::with_capacity((len - start) as usize);
        let _ = file.take(max_bytes as u64).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }

    pub fn describe(&self, job: &JobRecord, tail_bytes: usize) -> Value {
        json!({
            "job_id": job.job_id,
            "status": job.status.as_str(),
            "exit_code": job.exit_code,
            "command": job.command,
            "machine": job.machine_id,
            "sandbox": mode(&job.sandbox_profile),
            "log_tail": self.log_tail(job, tail_bytes),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn restart_checks_each_local_job_once_and_keeps_concurrent_exits() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let register = |pid| {
            store
                .register_job(&NewJob {
                    job_id: format!("job-{pid:02}"),
                    pid,
                    pgid: None,
                    start_time_ns: 42,
                    command: "test".into(),
                    sandbox_profile: "test".into(),
                    log_path: "out.log".into(),
                })
                .unwrap();
        };
        store.set_machine("away").unwrap();
        register(0);
        store.set_machine("here").unwrap();
        for pid in 1..=50 {
            register(pid);
        }
        std::fs::create_dir(dir.path().join("job-03")).unwrap();
        std::fs::write(exit_file(dir.path(), "job-03"), "7").unwrap();
        let jobs = JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
        let checked = RefCell::new(Vec::new());
        let dead = jobs
            .reconcile_with(|pid| {
                checked.borrow_mut().push(pid);
                if pid == 3 {
                    store
                        .set_job_status("job-03", 1, JobStatus::Exited, Some(9))
                        .unwrap();
                    return Ok(None);
                }
                if pid == 4 {
                    register(51);
                    store
                        .set_job_status("job-04", 1, JobStatus::Running, None)
                        .unwrap();
                    return Ok(None);
                }
                Ok(Some(ProcInfo {
                    start_token: if pid == 1 { 43 } else { 42 },
                    zombie: pid == 2,
                }))
            })
            .unwrap();
        assert_eq!(checked.into_inner(), (1..=50).collect::<Vec<_>>());
        assert_eq!(dead, ["job-01", "job-02"]);
        let exited = store.get_job("job-03").unwrap().unwrap();
        assert_eq!(
            (exited.status, exited.exit_code),
            (JobStatus::Exited, Some(9))
        );
        assert_eq!(store.running_job_count().unwrap(), 49);
    }

    #[test]
    fn a_command_whose_daemon_ends_before_recording_it_never_runs() {
        let dir = tempfile::Builder::new().prefix("a b!").tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let sandbox = Arc::new(Sandbox::detect());
        let jobs = JobManager::new(store, sandbox.clone(), dir.path());
        let exit = dir.path().join("exit");
        let ran = dir.path().join("ran");
        let command = if cfg!(windows) {
            "echo 100%!^&> ran & exit 7"
        } else {
            "echo '100%!&' > ran; exit 7"
        };
        for go in [false, true] {
            let cmd = jobs
                .shell_command("s", command, dir.path(), Some((&exit, true)))
                .unwrap();
            let spec = SandboxSpec::unsandboxed("owner");
            let log = dir.path().join("out.log");
            let mut job = sandbox.spawn_detached(&spec, &cmd, &log).unwrap();
            // The pipe closes as it does when the daemon ends.
            let mut held = job.child.stdin.take().unwrap();
            if go {
                held.write_all(b"go\n").unwrap();
            }
            drop(held);
            let code = job.child.wait().unwrap().code();
            assert_eq!((ran.exists(), exit.exists()), (go, go));
            assert!(!cfg!(windows) || !go || code == Some(7));
        }
        assert_eq!(std::fs::read_to_string(ran).unwrap().trim(), "100%!&");
        assert_eq!(std::fs::read_to_string(exit).unwrap().trim(), "7");
    }

    fn soon(done: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn signal(name: &str, pid: u32) {
        let status = std::process::Command::new("/bin/kill")
            .args([name, &pid.to_string()])
            .status();
        assert!(status.unwrap().success());
    }

    /// Ends process `pid` alone, with `code`, as any program may on Windows.
    #[cfg(windows)]
    fn end_with(pid: u32, code: u32) {
        let script = format!(
            "Get-CimInstance Win32_Process -Filter 'ProcessId={pid}' | \
             Invoke-CimMethod -MethodName Terminate -Arguments @{{Reason=[uint32]{code}}}"
        );
        let status = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .stdout(std::process::Stdio::null())
            .status();
        assert!(status.unwrap().success());
    }

    /// What a Windows job starts without handing on its open files, as `Start-Process` does, has no
    /// hold on the job's name, and its own parent has gone.
    #[cfg(windows)]
    #[test]
    fn a_windows_job_is_stopped_with_what_did_not_inherit_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let sandbox = Arc::new(Sandbox::detect());
        let jobs = JobManager::new(store.clone(), sandbox.clone(), dir.path());
        let spec = SandboxSpec::unsandboxed("owner");
        std::fs::write(
            dir.path().join("apart.ps1"),
            "$p = Start-Process ping -ArgumentList '-n 600 127.0.0.1' -WindowStyle Hidden -PassThru\n\
             Set-Content -Encoding ascii apart.tmp $p.Id\n\
             Move-Item apart.tmp apart",
        )
        .unwrap();
        let command = "powershell -NoProfile -ExecutionPolicy Bypass -File apart.ps1 \
                       & ping -n 600 127.0.0.1";
        let apart = || {
            let file = dir.path().join("apart");
            soon(|| file.exists());
            let pid = std::fs::read_to_string(&file).unwrap();
            std::fs::remove_file(file).unwrap();
            pid.trim().parse::<u32>().unwrap()
        };

        let id = jobs.start(&spec, command, dir.path(), "s").unwrap();
        let pid = apart();
        jobs.stop(&id).unwrap();
        soon(|| !ouro_sandbox::is_alive(pid));

        // Its shell is lost, whatever code that leaves, and the job is stopped later.
        let id = jobs.start(&spec, command, dir.path(), "s").unwrap();
        let pid = apart();
        end_with(store.get_job(&id).unwrap().unwrap().pid, 5);
        soon(|| jobs.status(&id).unwrap().status == JobStatus::Exited);
        assert_eq!(jobs.status(&id).unwrap().exit_code, Some(5));
        assert!(ouro_sandbox::is_alive(pid));
        jobs.stop(&id).unwrap();
        soon(|| !ouro_sandbox::is_alive(pid));

        // The daemon that started it is gone, and what that had open with it.
        let exit = dir.path().join("exit");
        let folder = dir.path().join("job-later");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("exit"), "").unwrap();
        let log = folder.join("out.log");
        let mut cmd = jobs
            .shell_command("s", command, dir.path(), Some((&exit, true)))
            .unwrap();
        cmd.container_name = Some(object_name("job-later"));
        let mut started = sandbox.spawn_detached(&spec, &cmd, &log).unwrap();
        drop(started.job.take().unwrap());
        store
            .register_job(&NewJob {
                job_id: "job-later".into(),
                pid: started.pid,
                pgid: None,
                start_time_ns: token(ouro_sandbox::created_at(started.pid).unwrap()),
                command: "test".into(),
                sandbox_profile: "none".into(),
                log_path: log.to_string_lossy().into_owned(),
            })
            .unwrap();
        let mut held = started.child.stdin.take().unwrap();
        held.write_all(b"go\n").unwrap();
        let pid = apart();
        jobs.stop("job-later").unwrap();
        soon(|| !ouro_sandbox::is_alive(pid));
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_shell_is_lost_when_it_noted_no_code_and_only_then() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let jobs = JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
        let spec = SandboxSpec::unsandboxed("owner");
        let watched = |command: &str| {
            let id = jobs.start_as(None, true, &spec, command, dir.path(), "s");
            id.unwrap()
        };
        let ended = |id: &str| {
            soon(|| jobs.status(id).unwrap().status != JobStatus::Running);
            let job = jobs.status(id).unwrap();
            (job.exit_code, jobs.was_cut_off(&job))
        };
        let id = watched("ping -n 600 127.0.0.1");
        end_with(store.get_job(&id).unwrap().unwrap().pid, 0);
        assert_eq!(ended(&id), (Some(0), true));
        let left = ouro_sandbox::named_members(&object_name(&id)).unwrap();
        assert_eq!(left.unwrap_or_default(), Vec::<u32>::new());
        for _ in 0..20 {
            assert_eq!(ended(&watched("exit 1")), (Some(1), false));
        }

        // A code that can't be saved is still told.
        let id = watched("ping -n 3 127.0.0.1 & exit 7");
        let exit = exit_file(dir.path(), &id);
        let taken = {
            use std::os::windows::fs::OpenOptionsExt;
            let mut open = std::fs::File::options();
            open.read(true).share_mode(1).open(exit).unwrap()
        };
        assert_eq!(ended(&id), (Some(7), true));
        drop(taken);
    }

    /// `cmd` leaves a longer one out without a word, and would then say it went well.
    #[cfg(windows)]
    #[test]
    fn a_windows_command_runs_whole_or_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let jobs = JobManager::new(store, Arc::new(Sandbox::detect()), dir.path());
        let spec = SandboxSpec::unsandboxed("owner");
        let command = |long: usize| {
            let start = "echo ";
            let end = ">ran&exit 7";
            // The two quotes put round it count.
            let fill = "x".repeat(long - start.len() - end.len() - 2);
            format!("{start}{fill}{end}")
        };
        let start = |long| jobs.start(&spec, &command(long), dir.path(), "s");
        let id = start(MOST_FOR_CMD).unwrap();
        soon(|| jobs.status(&id).unwrap().status == JobStatus::Exited);
        assert_eq!(jobs.status(&id).unwrap().exit_code, Some(7));
        let ran = std::fs::read_to_string(dir.path().join("ran")).unwrap();
        assert_eq!(
            ran.trim().len(),
            MOST_FOR_CMD - "echo >ran&exit 7".len() - 2
        );
        assert!(matches!(
            start(MOST_FOR_CMD + 1),
            Err(JobError::TooLong(long)) if long == MOST_FOR_CMD + 1
        ));
    }

    /// Whatever ended the shell, and wherever what the command started moved or writes to.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn only_a_watched_job_that_loses_its_shell_leaves_nothing_running() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let jobs = JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
        let spec = SandboxSpec::unsandboxed("owner");
        // Its helper moves to a group of its own, as under `timeout`, and closes all it was given.
        let command = "/usr/bin/perl -e 'setpgrp(0, 0) or die; mkdir \"moved\"; sleep 60' \
                       >/dev/null 2>&1 9>&- & echo up; wait";
        let started = |watched| {
            let id = jobs.start_as(None, watched, &spec, command, dir.path(), "s");
            let job = store.get_job(&id.unwrap()).unwrap().unwrap();
            soon(|| std::fs::remove_dir(dir.path().join("moved")).is_ok());
            job
        };
        let exits = |job: &JobRecord, code| {
            soon(|| jobs.status(&job.job_id).unwrap().status != JobStatus::Running);
            let job = jobs.status(&job.job_id).unwrap();
            assert_eq!((job.status, job.exit_code), (JobStatus::Exited, Some(code)));
        };
        let gone = |job: &JobRecord| members(job.pid).unwrap().is_empty();
        for (name, code) in [("-KILL", 137), ("-TERM", 143), ("-HUP", 129)] {
            let job = started(true);
            signal(name, job.pid);
            exits(&job, code);
            assert!(jobs.was_cut_off(&job));
            soon(|| gone(&job));
        }

        // Nothing starts any other job again, so its work goes on until it is stopped.
        let job = started(false);
        signal("-KILL", job.pid);
        exits(&job, 137);
        assert!(!gone(&job));
        jobs.stop(&job.job_id).unwrap();
        assert!(gone(&job));
        let helper = "sleep 60 & exit 137";
        let id = jobs.start(&spec, helper, dir.path(), "s").unwrap();
        let job = store.get_job(&id).unwrap().unwrap();
        exits(&job, 137);
        assert!(!gone(&job));
        jobs.stop(&id).unwrap();
        assert!(gone(&job));
        exits(&job, 137);

        let job = started(false);
        assert_eq!(jobs.stop(&job.job_id).unwrap().status, JobStatus::Killed);
        assert!(gone(&job));
    }

    /// The daemon was down as the shell ended, so only what is left can say whose it is.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn what_a_vanished_shell_left_is_ended_only_when_it_is_the_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let sandbox = Arc::new(Sandbox::detect());
        let jobs = JobManager::new(store.clone(), sandbox.clone(), dir.path());
        let runs = |pid: u32| members(pid).unwrap().len();
        // One that nobody waits for, whose command was killed and left one that writes elsewhere.
        let job = |id: &str, wrong_start: bool| {
            let folder = dir.path().join(id);
            std::fs::create_dir(&folder).unwrap();
            let (exit, log) = (folder.join("exit"), folder.join("out.log"));
            std::fs::write(&exit, "").unwrap();
            let command = "sleep 300 >/dev/null 2>&1 & exit 137";
            let cmd = jobs
                .shell_command("s", command, dir.path(), Some((&exit, true)))
                .unwrap();
            let spec = SandboxSpec::unsandboxed("owner");
            let mut started = sandbox.spawn_detached(&spec, &cmd, &log).unwrap();
            let first = inspect_process(started.pid).unwrap().unwrap();
            store
                .register_job(&NewJob {
                    job_id: id.into(),
                    pid: started.pid,
                    pgid: Some(started.pid),
                    start_time_ns: token(first.start_token) ^ u64::from(wrong_start),
                    command: "test".into(),
                    sandbox_profile: "none".into(),
                    log_path: log.to_string_lossy().into_owned(),
                })
                .unwrap();
            started
                .child
                .stdin
                .take()
                .unwrap()
                .write_all(b"go\n")
                .unwrap();
            started
        };

        let mut ours = job("job-ours", false);
        ours.child.wait().unwrap();
        assert_eq!(runs(ours.pid), 1);
        let exited = jobs.status("job-ours").unwrap();
        assert_eq!(exited.exit_code, Some(137));
        assert!(jobs.end_left_behind(&exited).unwrap());
        assert_eq!(runs(ours.pid), 0);
        let gone = jobs.status("job-ours").unwrap();
        assert_eq!(gone.exit_code, Some(137));
        assert!(jobs.was_cut_off(&gone));
        assert!(!jobs.end_left_behind(&gone).unwrap());

        // Another program has the job's id by now, and then only what that left does.
        let mut other = job("job-other", true);
        other.child.wait().unwrap();
        let pid = other.pid;
        let mut gone = jobs.status("job-other").unwrap();
        gone.log_path = dir.path().join("elsewhere").to_string_lossy().into_owned();
        std::fs::write(&gone.log_path, "").unwrap();
        let process = |start_token| {
            move |_| {
                Ok(Some(ProcInfo {
                    start_token,
                    zombie: false,
                }))
            }
        };
        gone.start_time_ns = 7;
        assert!(!jobs.end_left_with(&gone, process(8)).unwrap());
        let told = jobs.end_left_behind(&gone).unwrap_err().to_string();
        let left = members(pid).unwrap();
        assert_eq!(left.len(), 1);
        assert!(told.contains(&format!("process {}", left[0])), "{told}");
        assert!(matches!(
            jobs.end_left_with(&gone, |_| Err(std::io::ErrorKind::Other.into())),
            Err(JobError::Unchecked(..))
        ));
        // From before the machine restarted, nothing is the job's, whatever it looks like.
        let exit = std::fs::File::options()
            .write(true)
            .open(dir.path().join("job-other/exit"));
        let long_ago = std::time::UNIX_EPOCH + Duration::from_secs(1);
        exit.unwrap().set_modified(long_ago).unwrap();
        assert!(!jobs.end_left_with(&gone, process(7)).unwrap());
        assert_eq!(runs(pid), 1);
        ouro_sandbox::kill_group(pid);
    }

    /// A Mac out of process slots couldn't start `ps`, and every running job was called dead.
    #[test]
    fn only_a_look_that_worked_can_find_a_job_dead() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let jobs = JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
        let register = |id: &str| {
            store
                .register_job(&NewJob {
                    job_id: id.into(),
                    pid: 2_000_000_000,
                    pgid: None,
                    start_time_ns: 42,
                    command: "test".into(),
                    sandbox_profile: "test".into(),
                    log_path: "out.log".into(),
                })
                .unwrap();
        };
        let process = |start_token, zombie| {
            Ok(Some(ProcInfo {
                start_token,
                zombie,
            }))
        };
        let failed = |_| Err(std::io::ErrorKind::WouldBlock.into());
        register("job-kept");
        assert!(jobs.reconcile_with(failed).unwrap().is_empty());
        assert_eq!(
            jobs.status_with("job-kept", failed).unwrap().status,
            JobStatus::Running
        );
        let stopped = jobs.kill_with("job-kept", failed);
        assert!(matches!(stopped, Err(JobError::Unchecked(..))));
        let seen = jobs.status_with("job-kept", |_| process(42, false));
        assert_eq!(seen.unwrap().status, JobStatus::Running);

        // A new process knows a job it didn't start by its pid and its start time.
        let own = std::process::id();
        let started = inspect_process(own).unwrap().unwrap().start_token;
        for (id, start_time_ns, status) in [
            ("job-live", token(started), JobStatus::Running),
            ("job-older", token(started) + 1, JobStatus::Dead),
        ] {
            store
                .register_job(&NewJob {
                    job_id: id.into(),
                    pid: own,
                    pgid: None,
                    start_time_ns,
                    command: "test".into(),
                    sandbox_profile: "test".into(),
                    log_path: "out.log".into(),
                })
                .unwrap();
            assert_eq!(jobs.status(id).unwrap().status, status);
        }
        store
            .set_job_status("job-live", 1, JobStatus::Exited, None)
            .unwrap();

        // Its end is recorded by the thread that waits on it, not by a look that came first.
        register("job-waited");
        waited().get_or_insert_default().insert("job-waited".into());
        assert!(jobs.reconcile_with(|_| Ok(None)).unwrap() == ["job-kept"]);
        assert_eq!(
            jobs.status("job-waited").unwrap().status,
            JobStatus::Running
        );
        no_longer_waits("job-waited");
        assert_eq!(jobs.status("job-waited").unwrap().status, JobStatus::Dead);

        // A kill that lands as the job ends leaves that thread the time to say how it ended.
        register("job-ending");
        waited().get_or_insert_default().insert("job-ending".into());
        let ended = std::thread::scope(|threads| {
            threads.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                store
                    .set_job_status("job-ending", 1, JobStatus::Exited, Some(3))
                    .unwrap();
                no_longer_waits("job-ending");
            });
            jobs.kill_with("job-ending", |_| Ok(None)).unwrap()
        });
        assert_eq!(
            (ended.status, ended.exit_code),
            (JobStatus::Exited, Some(3))
        );

        let looks: [(&str, &dyn Fn(u32) -> Look); 3] = [
            ("job-gone", &|_| Ok(None)),
            ("job-zombie", &|_| process(42, true)),
            ("job-reused-pid", &|_| process(43, false)),
        ];
        for (id, look) in looks {
            register(id);
            assert_eq!(jobs.status_with(id, look).unwrap().status, JobStatus::Dead);
            // Its pid is nobody's now, or another's, so a kill touches nothing.
            let id = format!("{id}-kill");
            register(&id);
            assert_eq!(jobs.kill_with(&id, look).unwrap().status, JobStatus::Dead);
        }
    }
}
