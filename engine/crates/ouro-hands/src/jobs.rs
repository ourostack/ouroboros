//! Background jobs that survive daemon restarts. Every job is registered in the `ouro-arc`
//! SQLite WAL (pid, process group, start-time token, log path) before this call returns, and
//! its process leads its own group, so a restarted daemon re-attaches to live jobs, finalizes
//! the ones that finished while it was down and marks only genuinely vanished ones `dead`.

use ouro_arc::{ArcError, ArcStore, JobRecord, JobStatus, NewJob};
use ouro_core::{Clock, OsRng, SystemClock, ToolContext, Trust, random_hex};
#[cfg(windows)]
use ouro_sandbox::inspect_job_process as inspect_process;
#[cfg(not(windows))]
use ouro_sandbox::inspect_process;
use ouro_sandbox::{
    CommandSpec, ContainerHandle, ContainerRuntime, Detached, ProcInfo, Sandbox, SandboxError,
    SandboxSpec, boot_session_id, booted_at, kill_tree, open_plain,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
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
    #[error("job files: {0}")]
    Io(String),
    #[error("job `{0}` wasn't stopped: its process couldn't be checked just now ({1}). Try again.")]
    Unchecked(String, std::io::Error),
    #[error(
        "job `{0}` wasn't stopped: the process ID alone cannot identify the original job. Check its output with `job_status`."
    )]
    Unidentified(String),
    #[error("could not confirm stopping job `{0}`: {1}. Check `job_status` before trying again.")]
    StopFailed(String, std::io::Error),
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
        "windows" => "windows: AppContainer, no bundle files or network".into(),
        backend => format!("{backend}: workspace files only, no network"),
    }
}

/// What a look at a pid found: its process, none, or an error when the look itself failed.
type Look = std::io::Result<Option<ProcInfo>>;

/// The jobs a thread of this process waits on. That thread records how each ends, so a look that
/// comes just after the end must not call it dead first (Windows keeps no exit file to go by).
type Waiters = HashMap<String, Arc<Mutex<()>>>;
static WAITED: Mutex<Option<Waiters>> = Mutex::new(None);

fn waited() -> MutexGuard<'static, Option<Waiters>> {
    WAITED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait_here(id: &str) -> Arc<Mutex<()>> {
    let finish = Arc::new(Mutex::new(()));
    waited()
        .get_or_insert_default()
        .insert(id.to_owned(), finish.clone());
    finish
}

fn waits_here(id: &str) -> bool {
    waited().as_ref().is_some_and(|ids| ids.contains_key(id))
}

/// How long a kill gives the thread that waits on a job to record that it had just ended.
// 1s: agent slugger-mini 2026-12-29, ouroboros#4762, the thread only has to save one row; guess
const RECORD_WAIT: Duration = Duration::from_secs(1);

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

/// The registry column is a signed 64-bit integer, so the token keeps 63 bits.
fn token(raw: u64) -> u64 {
    raw & (i64::MAX as u64)
}

fn exit_file(dir: &Path, id: &str) -> PathBuf {
    dir.join(id).join("exit")
}

fn read_exit(dir: &Path, id: &str) -> Option<i32> {
    // The command may write this file too, so no more of it is read than an exit code takes.
    let file = open_plain(&exit_file(dir, id)).ok()?;
    let code = std::io::read_to_string(file.take(16)).ok()?;
    code.trim().parse().ok()
}

/// Whether a job is from before the machine last started: by the boot it ran in when both boots are
/// known, which a change of the clock can't alter, else by the times.
fn ended_before_boot(
    ended: Option<std::time::SystemTime>,
    booted: Option<std::time::SystemTime>,
    ran_in: Option<&str>,
    current: Option<&str>,
) -> bool {
    let known = |id: &&str| valid_boot_id(id);
    match ran_in.filter(known).zip(current.filter(known)) {
        Some((ran_in, current)) => !ran_in.eq_ignore_ascii_case(current),
        None => ended.zip(booted).is_some_and(|(ended, boot)| ended < boot),
    }
}

fn valid_boot_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn write_boot_id(dir: &Path, id: &str) -> std::io::Result<()> {
    use std::io::Write;
    ouro_core::private_files::options()
        .write(true)
        .create_new(true)
        .open(dir.join("boot"))?
        .write_all(id.as_bytes())
}

fn read_boot_id(dir: &Path) -> Option<String> {
    // A UUID has 36 ASCII characters; one extra byte detects trailing data.
    let file = open_plain(&dir.join("boot")).ok()?;
    std::io::read_to_string(file.take(37)).ok()
}

#[cfg(target_os = "macos")]
fn write_birth(dir: &Path, pid: u32) -> std::io::Result<()> {
    use std::io::Write;
    let (seconds, micros) = ouro_sandbox::inspect_process_birth(pid)?
        .ok_or_else(|| std::io::Error::other("job process birth could not be recorded"))?;
    let mut file = ouro_core::private_files::options()
        .write(true)
        .create_new(true)
        .open(dir.join("birth"))?;
    file.write_all(&seconds.to_le_bytes())?;
    file.write_all(&micros.to_le_bytes())
}

#[cfg(target_os = "macos")]
fn read_birth(dir: &Path) -> std::io::Result<(i64, i32)> {
    let mut file = open_plain(&dir.join("birth"))?;
    let mut seconds = [0; 8];
    let mut micros = [0; 4];
    file.read_exact(&mut seconds)?;
    file.read_exact(&mut micros)?;
    if file.read(&mut [0])? != 0 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok((i64::from_le_bytes(seconds), i32::from_le_bytes(micros)))
}

/// Whether what a look at the job's pid found is the job; `None` when that can't be told.
fn still_runs(job: &JobRecord, look: Look) -> Option<bool> {
    match look.ok()? {
        Some(found) if !found.zombie => {
            (job.start_time_ns != 0).then(|| token(found.start_token) == job.start_time_ns)
        }
        _ => Some(false),
    }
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
        name: format!("ouro-{}", job.job_id),
    })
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
                || still_runs(job, inspect(job.pid)).unwrap_or(true)
        }
    }

    /// Re-attaches after a restart. Live jobs stay `running`; finished ones take their recorded
    /// exit code; the rest become `dead`. Returns the ids marked dead.
    pub fn reconcile(&self) -> Result<Vec<String>, JobError> {
        self.reconcile_with(inspect_process)
    }

    fn reconcile_with(&self, inspect: impl Fn(u32) -> Look) -> Result<Vec<String>, JobError> {
        let elsewhere = self.store.elsewhere();
        let boot = boot_session_id().filter(|id| valid_boot_id(id));
        let mut missing = HashMap::new();
        for job in self.store.list_jobs(Some(JobStatus::Running))? {
            if waits_here(&job.job_id) || elsewhere(job.machine_id.as_deref()) {
                continue;
            }
            match still_runs(&job, inspect(job.pid)) {
                // One an older version started has no boot recorded, and it's running in this one.
                Some(true) => {
                    if let Some(boot) = &boot {
                        let _ = write_boot_id(&self.dir.join(&job.job_id), boot);
                    }
                }
                Some(false) if !self.finalize(&job)? => {
                    missing.insert(job.job_id, job.generation);
                }
                _ => {}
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

    /// Foreground commands and jobs get the same child-only environment. A Unix job's outer
    /// shell also records its exit code so a restarted daemon can recover it. `limit_ms` is when
    /// Ouro stops the command, if it does: what outlives it no longer has its turn's trust.
    pub(crate) fn shell_command(
        &self,
        ctx: &ToolContext,
        limit_ms: Option<u64>,
        command: &str,
        cwd: &Path,
        _exit: Option<&Path>,
    ) -> Result<CommandSpec, JobError> {
        // Only the agent's command gets normal checkout modes. The job's outer shell
        // keeps the daemon's mask when it writes the exit file.
        //
        // It runs in bash, as agents write it: `echo` in a Mac's `/bin/sh` drops everything after a
        // `\c`. Looked for here because a container may have none.
        #[cfg(not(windows))]
        const RUN: &str = r#"umask 022 && if [ -x /bin/bash ]; then exec /bin/bash -c "$1"; else exec /bin/sh -c "$1"; fi"#;
        #[cfg(windows)]
        let mut cmd = CommandSpec::windows_shell(command, cwd);
        #[cfg(not(windows))]
        let mut cmd = if let Some(exit) = _exit {
            CommandSpec::new(
                "/bin/sh",
                &[
                    "-c",
                    &format!(r#"({RUN}); printf '%s' "$?" > "$2""#),
                    "ouro-job",
                    command,
                    &exit.to_string_lossy(),
                ],
                cwd,
            )
        } else {
            CommandSpec::new("/bin/sh", &["-c", RUN, "ouro-shell", command], cwd)
        };
        let id = self.store.shell_session_id(&ctx.session_id)?;
        #[cfg(windows)]
        if ctx.trust != Trust::Family {
            cmd.deadline = limit_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        }
        let until_ms = limit_ms.map(|limit| SystemClock.now_ms().saturating_add(limit));
        cmd.env.push(("OURO_SESSION_ID".into(), id));
        cmd.env
            .push((Trust::SHELL_ENV.into(), ctx.trust.for_shell(until_ms)));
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
        ctx: &ToolContext,
    ) -> Result<String, JobError> {
        // Native confinement is foreground-only. Don't run its probes to refuse a job.
        #[cfg(windows)]
        if !spec.unsandboxed
            && (matches!(spec.container, ouro_sandbox::ContainerPolicy::Never)
                || self.sandbox.select(spec)?.backend == ouro_sandbox::BackendKind::Windows)
        {
            return Err(SandboxError::Unavailable {
                missing: vec!["Windows AppContainer commands must run in the foreground; omit background and wake_on".into()],
            }.into());
        }
        let id = format!("job-{}", random_hex(&OsRng, 6));
        let job_dir = self.dir.join(&id);
        ouro_core::private_files::create_dir(&self.dir).map_err(|e| JobError::Io(e.to_string()))?;
        let log = job_dir.join("out.log");
        let exit = exit_file(&self.dir, &id);
        let mut cmd = self.shell_command(ctx, None, command, cwd, Some(&exit))?;
        std::fs::create_dir_all(&job_dir).map_err(|e| JobError::Io(e.to_string()))?;
        // A watch may try this again every minute.
        let undo = || {
            let _ = std::fs::remove_dir_all(&job_dir);
        };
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
        if let Some(boot) = boot_session_id().filter(|id| valid_boot_id(id)) {
            write_boot_id(&job_dir, &boot).map_err(|e| {
                undo();
                JobError::Io(e.to_string())
            })?;
        }
        cmd.container_name = Some(format!("ouro-{id}"));
        // Its thread is made first: a job nobody could wait on is never started.
        let (started, starts) = mpsc::channel::<(Detached, Arc<Mutex<()>>)>();
        let store = Arc::clone(&self.store);
        let dir = self.dir.clone();
        let job_id = id.clone();
        std::thread::Builder::new()
            .spawn(move || {
                let Ok((mut detached, finish)) = starts.recv() else {
                    return;
                };
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                let observed = ouro_core::process_tree::wait(&detached.child);
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                let status = detached.child.wait().ok();
                let _finishing = finish.lock().unwrap_or_else(PoisonError::into_inner);
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                let status = observed.and_then(|_| detached.child.wait()).ok();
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
        #[cfg(target_os = "macos")]
        if let Err(error) = write_birth(&job_dir, detached.pid) {
            kill_tree(detached.pid, detached.container.as_ref());
            let _ = detached.child.wait();
            undo();
            return Err(JobError::Io(error.to_string()));
        }
        let found = inspect_process(detached.pid).ok().flatten();
        let token = found.map_or(0, |i| token(i.start_token));
        let finish = wait_here(&id);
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
        let _ = started.send((detached, finish));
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

    /// Whether the machine's restart ended the job.
    /// A shutdown signals every process, and a job's shell can note its command's end before it
    /// is stopped itself, which reads like an end of the command's own.
    pub fn ended_by_restart(&self, job: &JobRecord) -> bool {
        if job.status != JobStatus::Exited
            || !job.exit_code.is_some_and(|code| code > 128)
            || read_exit(&self.dir, &job.job_id).is_none()
        {
            return false;
        }
        let ended = std::fs::metadata(exit_file(&self.dir, &job.job_id))
            .and_then(|file| file.modified())
            .ok();
        let ran_in = read_boot_id(&self.dir.join(&job.job_id));
        let current = boot_session_id();
        ended_before_boot(ended, booted_at(), ran_in.as_deref(), current.as_deref())
    }

    pub fn list(&self) -> Result<Vec<JobRecord>, JobError> {
        Ok(self.store.list_jobs(None)?)
    }

    /// Kills the whole process tree and records `killed`; a finished job is left as it ended. A
    /// process that can't be looked at may be another by now, so it isn't touched.
    pub fn kill(&self, id: &str) -> Result<JobRecord, JobError> {
        self.kill_if_running(id).map(|(job, _)| job)
    }

    /// The record and whether this caller changed a running job to killed.
    pub fn kill_if_running(&self, id: &str) -> Result<(JobRecord, bool), JobError> {
        self.kill_with(id, inspect_process, |job, container| {
            ouro_sandbox::try_kill_tree_checked(job.pid, container, |info| {
                if token(info.start_token) != job.start_time_ns {
                    return Ok(false);
                }
                #[cfg(target_os = "macos")]
                {
                    let original = read_birth(&self.dir.join(&job.job_id))?;
                    Ok(ouro_sandbox::inspect_process_birth(job.pid)? == Some(original))
                }
                #[cfg(not(target_os = "macos"))]
                Ok(true)
            })
        })
    }

    fn kill_with(
        &self,
        id: &str,
        inspect: impl Fn(u32) -> Look,
        stop: impl FnOnce(&JobRecord, Option<&ContainerHandle>) -> std::io::Result<bool>,
    ) -> Result<(JobRecord, bool), JobError> {
        let job = self.recorded(id)?;
        if job.status != JobStatus::Running {
            return Ok((job, false));
        }
        if let Some(machine) = job.machine_id.as_deref()
            && self.store.elsewhere()(Some(machine))
        {
            return Err(JobError::Elsewhere(id.into(), machine.into()));
        }
        let seen = inspect(job.pid).map_err(|e| JobError::Unchecked(id.into(), e))?;
        // Keep a job of unknown identity during reconciliation, but never signal it by PID alone.
        if let Some(process) = &seen
            && !process.zombie
            && (job.start_time_ns == 0 || token(process.start_token) == 0)
        {
            return Err(JobError::Unidentified(id.into()));
        }
        if seen.as_ref().is_none_or(|process| process.zombie) {
            let until = Instant::now() + RECORD_WAIT;
            while waits_here(id) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // Let a natural exit win, but don't let the waiter label the result of our stop
        // as an ordinary exit. No database or global lock is held while signalling.
        let finish = waited().as_ref().and_then(|jobs| jobs.get(id).cloned());
        let _finishing = finish
            .as_ref()
            .map(|lock| lock.lock().unwrap_or_else(PoisonError::into_inner));
        let job = self.status_with(id, |_| Ok(seen.clone()))?;
        if job.status != JobStatus::Running {
            return Ok((job, false));
        }
        if !stop(&job, container_of(&job).as_ref())
            .map_err(|error| JobError::StopFailed(id.into(), error))?
        {
            return Ok((self.status(id)?, false));
        }
        let mut generation = job.generation;
        loop {
            match self
                .store
                .set_job_status(id, generation, JobStatus::Killed, None)
            {
                Ok(_) => return Ok((self.recorded(id)?, true)),
                Err(ArcError::Conflict { .. }) => {
                    let current = self.recorded(id)?;
                    // A concurrent scan only knew the process was gone. Refine that one
                    // observation, never a recorded exit or another caller's stop.
                    if generation != job.generation
                        || current.generation != job.generation + 1
                        || current.status != JobStatus::Dead
                        || current.pid != job.pid
                        || current.start_time_ns != job.start_time_ns
                    {
                        return Ok((current, false));
                    }
                    generation = current.generation;
                }
                Err(error) => return Err(error.into()),
            }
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
        let whole = match start {
            0 => &buf[..],
            _ => ouro_core::console::after_cut(&buf),
        };
        ouro_core::console::read_lossy(whole)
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
    fn a_known_boot_decides_over_the_clock_and_an_unknown_one_leaves_it_to_the_times() {
        let time = |seconds| Some(std::time::UNIX_EPOCH + Duration::from_secs(seconds));
        let current = "12345678-1234-1234-1234-123456789abc";
        let previous = "abcdefab-1234-1234-1234-123456789abc";
        let upper = current.to_uppercase();
        for (ended, earlier) in [(100, true), (300, false)] {
            let before = |ran_in, now| ended_before_boot(time(ended), time(200), ran_in, now);
            assert!(before(Some(previous), Some(current)));
            assert!(!before(Some(current), Some(current)));
            assert!(!before(Some(current), Some(&upper)));
            for (ran_in, now) in [
                (None, None),
                (None, Some(current)),
                (Some(previous), None),
                (Some("bad"), Some(current)),
                (Some(previous), Some("bad")),
            ] {
                assert_eq!(before(ran_in, now), earlier, "{ran_in:?} {now:?}");
            }
        }
        assert!(!ended_before_boot(None, time(200), None, None));
        assert!(!ended_before_boot(time(100), None, None, None));
    }

    #[test]
    fn boot_evidence_is_private_and_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let boot = "12345678-1234-1234-1234-123456789abc";
        assert!(read_boot_id(dir.path()).is_none());
        write_boot_id(dir.path(), boot).unwrap();
        assert_eq!(read_boot_id(dir.path()).as_deref(), Some(boot));
        assert!(write_boot_id(dir.path(), "other").is_err());
        assert_eq!(read_boot_id(dir.path()).as_deref(), Some(boot));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(dir.path().join("boot"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
        std::fs::write(dir.path().join("boot"), format!("{boot}extra")).unwrap();
        assert!(!valid_boot_id(&read_boot_id(dir.path()).unwrap()));
    }

    /// A job an older version started runs on through the update, then ends as the clock steps.
    #[cfg(unix)]
    #[test]
    fn a_running_job_with_no_boot_recorded_gets_the_one_it_is_seen_running_in() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let jobs = JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
        let own = std::process::id();
        let started = token(inspect_process(own).unwrap().unwrap().start_token);
        let away = "00000000-0000-0000-0000-000000000000";
        for (id, start_time_ns) in [
            ("job-seen", started),
            ("job-recorded", started),
            // Its process was never looked at, so whose pid this is can't be told.
            ("job-unsure", 0),
        ] {
            std::fs::create_dir(dir.path().join(id)).unwrap();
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
        }
        write_boot_id(&dir.path().join("job-recorded"), away).unwrap();
        assert!(
            jobs.reconcile_with(|_| Err(std::io::ErrorKind::WouldBlock.into()))
                .unwrap()
                .is_empty()
        );
        assert_eq!(read_boot_id(&dir.path().join("job-seen")), None);

        assert!(jobs.reconcile().unwrap().is_empty());
        let recorded = |id: &str| read_boot_id(&dir.path().join(id));
        assert_eq!(recorded("job-seen"), boot_session_id());
        assert_eq!(recorded("job-recorded").as_deref(), Some(away));
        assert_eq!(recorded("job-unsure"), None);

        for (id, restarted) in [("job-seen", false), ("job-unsure", true)] {
            std::fs::write(exit_file(dir.path(), id), "143").unwrap();
            let exit = std::fs::File::options()
                .write(true)
                .open(exit_file(dir.path(), id))
                .unwrap();
            exit.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))
                .unwrap();
            store
                .set_job_status(id, 1, JobStatus::Exited, Some(143))
                .unwrap();
            let job = store.get_job(id).unwrap().unwrap();
            assert_eq!(jobs.ended_by_restart(&job), restarted, "{id}");
        }
    }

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

    /// A Mac out of process slots couldn't start `ps`, and every running job was called dead.
    #[test]
    fn only_a_look_that_worked_can_find_a_job_dead() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let jobs = JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
        let register = |id: &str, start_time_ns| {
            store
                .register_job(&NewJob {
                    job_id: id.into(),
                    pid: 2_000_000_000,
                    pgid: None,
                    start_time_ns,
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
        register("job-kept", 42);
        assert!(jobs.reconcile_with(failed).unwrap().is_empty());
        assert_eq!(
            jobs.status_with("job-kept", failed).unwrap().status,
            JobStatus::Running
        );
        let no_signal = |_: &JobRecord, _: Option<&ContainerHandle>| -> std::io::Result<bool> {
            panic!("an unverified or finished job must never be signalled")
        };
        let stopped = jobs.kill_with("job-kept", failed, no_signal);
        assert!(matches!(stopped, Err(JobError::Unchecked(..))));
        let seen = jobs.status_with("job-kept", |_| process(42, false));
        assert_eq!(seen.unwrap().status, JobStatus::Running);
        let refused = jobs.kill_with(
            "job-kept",
            |_| process(42, false),
            |_, _| Err(std::io::ErrorKind::PermissionDenied.into()),
        );
        assert!(matches!(refused, Err(JobError::StopFailed(..))));
        let kept = jobs.recorded("job-kept").unwrap();
        assert_eq!((kept.status, kept.generation), (JobStatus::Running, 1));
        register("job-raced", 42);
        let (ended, killed) = jobs
            .kill_with(
                "job-raced",
                |_| process(42, false),
                |_, _| {
                    store
                        .set_job_status("job-raced", 1, JobStatus::Exited, Some(0))
                        .unwrap();
                    Ok(false)
                },
            )
            .unwrap();
        assert_eq!((ended.status, killed), (JobStatus::Exited, false));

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
        register("job-waited", 42);
        wait_here("job-waited");
        assert!(jobs.reconcile_with(|_| Ok(None)).unwrap() == ["job-kept"]);
        assert_eq!(
            jobs.status("job-waited").unwrap().status,
            JobStatus::Running
        );
        no_longer_waits("job-waited");
        assert_eq!(jobs.status("job-waited").unwrap().status, JobStatus::Dead);

        // A kill that lands as the job ends leaves that thread the time to say how it ended.
        register("job-ending", 42);
        wait_here("job-ending");
        let (ended, killed) = std::thread::scope(|threads| {
            threads.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                store
                    .set_job_status("job-ending", 1, JobStatus::Exited, Some(3))
                    .unwrap();
                no_longer_waits("job-ending");
            });
            jobs.kill_with("job-ending", |_| Ok(None), no_signal)
                .unwrap()
        });
        assert!(!killed, "the command finished before it could be stopped");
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
            register(id, 42);
            assert_eq!(jobs.status_with(id, look).unwrap().status, JobStatus::Dead);
            // Its pid is nobody's now, or another's, so a kill touches nothing.
            let id = format!("{id}-kill");
            register(&id, 42);
            let (job, killed) = jobs.kill_with(&id, look, no_signal).unwrap();
            assert_eq!(job.status, JobStatus::Dead);
            assert!(!killed);
        }

        // After restart there is no local waiter. A scan can see the exit before the
        // successful stop returns, but it cannot tell what ended the process.
        register("job-reconciled", 42);
        let (job, killed) = jobs
            .kill_with(
                "job-reconciled",
                |_| process(42, false),
                |_, _| {
                    assert_eq!(
                        jobs.reconcile_with(|_| Ok(None)).unwrap(),
                        ["job-reconciled"]
                    );
                    Ok(true)
                },
            )
            .unwrap();
        assert_eq!((job.status, killed), (JobStatus::Killed, true));
        let (_, repeated) = jobs.kill_with("job-reconciled", failed, no_signal).unwrap();
        assert!(!repeated);

        for (id, saved, current) in [
            ("no-start", 0, 42),
            ("no-identity", 0, 0),
            ("no-look", 42, 0),
        ] {
            register(id, saved);
            let stopped = jobs.kill_with(id, |_| process(current, false), no_signal);
            assert!(matches!(stopped, Err(JobError::Unidentified(_))));
            let warning = crate::shell::watch_failure(id, "registration failed", stopped);
            assert!(warning.contains(id) && warning.contains("may still be running"));
            assert!(warning.contains("registration failed") && warning.contains("job_status"));
            assert_eq!(jobs.recorded(id).unwrap().status, JobStatus::Running);
        }
    }

    #[test]
    fn a_log_tail_starts_at_a_whole_letter_and_reads_the_consoles() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let log = dir.path().join("out.log");
        store
            .register_job(&NewJob {
                job_id: "job-1".into(),
                pid: 1,
                pgid: None,
                start_time_ns: 42,
                command: "test".into(),
                sandbox_profile: "test".into(),
                log_path: log.to_string_lossy().into_owned(),
            })
            .unwrap();
        let job = store.get_job("job-1").unwrap().unwrap();
        let jobs = JobManager::new(store, Arc::new(Sandbox::detect()), dir.path());
        std::fs::write(&log, "→ build ok").unwrap();
        assert_eq!(jobs.log_tail(&job, 100), "→ build ok");
        assert_eq!(jobs.log_tail(&job, 11), " build ok");
        if cfg!(windows) {
            std::fs::write(&log, b"caf\x82 ok").unwrap();
            assert_eq!(jobs.log_tail(&job, 100), "café ok");
        }
    }
}
