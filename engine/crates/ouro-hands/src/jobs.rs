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
    SandboxSpec, booted_at, container_running, job_argument_matches, kill_tree, open_plain,
    try_kill_tree, try_remove_container,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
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
        backend => format!("{backend}: workspace files only, no network"),
    }
}

/// What a look at a pid found: its process, none, or an error when the look itself failed.
type Look = std::io::Result<Option<ProcInfo>>;

/// Whether a container still runs, or `None` when its runtime can't say.
type LookInside = fn(&ContainerHandle) -> Option<bool>;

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
    container_running: LookInside,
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

fn finish_waited(
    store: &ArcStore,
    dir: &Path,
    id: &str,
    mut detached: Detached,
    finish: &Mutex<()>,
    container_running: LookInside,
) {
    let status = detached.child.wait().ok();
    // Losing the host client does not establish that the command in its container ended.
    let completed = read_exit(dir, id).is_some()
        || detached
            .container
            .as_ref()
            .is_none_or(|c| container_running(c) == Some(false));
    let recorded = read_exit(dir, id);
    let code = recorded.or_else(|| status.and_then(ouro_sandbox::exit_code));
    let _finishing = finish.lock().unwrap_or_else(PoisonError::into_inner);
    if completed
        && let Ok(Some(job)) = store.get_job(id)
        && job.status == JobStatus::Running
    {
        let _ = store.set_job_status(id, job.generation, JobStatus::Exited, code);
    }
    no_longer_waits(id);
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
            container_running,
        }
    }

    /// The store the jobs are registered in.
    pub fn store(&self) -> &ArcStore {
        &self.store
    }

    fn identity(&self, job: &JobRecord, info: &ProcInfo) -> Option<bool> {
        if let Some(same) =
            info.matches_start(job.start_time_ns, job.start_unix_us, i64::MAX as u64)
        {
            return Some(same);
        }
        if !cfg!(target_os = "macos") {
            return None;
        }
        // A runtime's host pid/arguments need not identify the process inside its container.
        if !matches!(
            job.sandbox_profile.split(':').next(),
            Some("none" | "seatbelt")
        ) {
            return None;
        }
        // The bundle can be reopened through a path alias. Only the persisted launch spelling,
        // not today's manager directory, establishes what the original argv must have contained.
        let log = Path::new(&job.log_path);
        if log.file_name()?.to_str()? != "out.log"
            || log.parent()?.file_name()?.to_str()? != job.job_id.as_str()
        {
            return None;
        }
        job_argument_matches(job.pid, info, &log.with_file_name("exit"))
            .ok()
            .flatten()
    }

    /// Whether the process a look found is the one that was started for the job.
    fn client(&self, job: &JobRecord, look: Look) -> Option<bool> {
        match look.ok()? {
            Some(info) if !info.zombie => self.identity(job, &info),
            _ => Some(false),
        }
    }

    /// Whether a job of this machine still runs, or `None` when nothing here settles it.
    fn runs(
        &self,
        job: &JobRecord,
        look: Look,
        ask: impl Fn(&ContainerHandle) -> Option<bool>,
    ) -> Option<bool> {
        match self.client(job, look) {
            Some(true) => Some(true),
            // A host runtime's death does not establish that its container ended, and one that may
            // still live can be about to start a container that isn't there yet.
            client => container_of(job).map_or(client, |container| match ask(&container) {
                Some(false) => client,
                running => running,
            }),
        }
    }

    /// Re-attaches after a restart. Live jobs stay `running`; finished ones take their recorded
    /// exit code; the rest become `dead`. Returns the ids marked dead.
    pub fn reconcile(&self) -> Result<Vec<String>, JobError> {
        self.reconcile_with(inspect_process)
    }

    fn reconcile_with(&self, inspect: impl Fn(u32) -> Look) -> Result<Vec<String>, JobError> {
        let elsewhere = self.store.elsewhere();
        // A runtime that couldn't say once is stuck or isn't up, and isn't waited for again.
        let silent = std::cell::RefCell::new(HashSet::new());
        let ask = |container: &ContainerHandle| {
            if silent.borrow().contains(&container.runtime) {
                return None;
            }
            let said = (self.container_running)(container);
            if said.is_none() {
                silent.borrow_mut().insert(container.runtime);
            }
            said
        };
        let mut missing = HashMap::new();
        for job in self.store.list_jobs(Some(JobStatus::Running))? {
            // Another machine's job runs until that machine says otherwise: its pid means nothing
            // here.
            if elsewhere(job.machine_id.as_deref()) || waits_here(&job.job_id) {
                continue;
            }
            let runs = self.runs(&job, inspect(job.pid), ask);
            // A command can write the exit file too, so what is seen running isn't judged by it.
            // Read after the look: it may have ended, and said how, meanwhile.
            if runs != Some(true) && !self.finalize(&job)? && runs == Some(false) {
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
        exit: Option<&Path>,
    ) -> Result<CommandSpec, JobError> {
        // Only the agent's command gets normal checkout modes. The job's outer shell
        // keeps the daemon's mask when it writes the exit file.
        //
        // It runs in bash, as agents write it: `echo` in a Mac's `/bin/sh` drops everything after a
        // `\c`. Looked for here because a container may have none.
        const RUN: &str = r#"umask 022 && if [ -x /bin/bash ]; then exec /bin/bash -c "$1"; else exec /bin/sh -c "$1"; fi"#;
        let mut cmd = if cfg!(windows) {
            CommandSpec::new("cmd", &["/C", command], cwd)
        } else if let Some(exit) = exit {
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
        cmd.container_name = Some(format!("ouro-{id}"));
        // Its thread is made first: a job nobody could wait on is never started.
        let (started, starts) = mpsc::channel::<(Detached, Arc<Mutex<()>>)>();
        let store = Arc::clone(&self.store);
        let dir = self.dir.clone();
        let job_id = id.clone();
        let container_running = self.container_running;
        std::thread::Builder::new()
            .spawn(move || {
                let Ok((detached, finish)) = starts.recv() else {
                    return;
                };
                finish_waited(&store, &dir, &job_id, detached, &finish, container_running);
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
        let token = found.as_ref().map_or(0, |i| token(i.saved_token()));
        let finish = wait_here(&id);
        let registered = self.store.register_job(&NewJob {
            job_id: id.clone(),
            pid: detached.pid,
            pgid: Some(detached.pgid),
            start_time_ns: token,
            start_unix_us: found.and_then(|i| i.start_unix_us),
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
        let job = self.recorded(id)?;
        if job.status != JobStatus::Running || self.store.elsewhere()(job.machine_id.as_deref()) {
            return Ok(job);
        }
        let runs = self.runs(&job, inspect(job.pid), self.container_running);
        if runs == Some(true) {
            return Ok(job);
        }
        if !self.finalize(&job)? {
            if runs.is_none() {
                return Ok(job);
            }
            self.store
                .mark_orphans_dead(&|j| j.job_id != id || j.generation != job.generation)?;
        }
        self.recorded(id)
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
        self.kill_with(id, inspect_process, |pid, container| {
            match (pid, container) {
                (Some(pid), container) => try_kill_tree(pid, container),
                (None, Some(container)) => try_remove_container(container).map(|()| true),
                (None, None) => Ok(false),
            }
        })
    }

    /// `stop` gets the pid only when its process is known to be the job's.
    fn kill_with(
        &self,
        id: &str,
        inspect: impl Fn(u32) -> Look,
        stop: impl FnOnce(Option<u32>, Option<&ContainerHandle>) -> std::io::Result<bool>,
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
        let container = container_of(&job);
        // Never signalled by its pid alone. Its container has a name of its own, so that can be
        // ended without touching the process.
        let pid = if self.client(&job, Ok(seen)) == Some(true) {
            Some(job.pid)
        } else {
            match container.as_ref().map(|c| (self.container_running)(c)) {
                Some(Some(true)) => None,
                Some(None) => {
                    let silent = std::io::Error::other("its container runtime didn't answer");
                    return Err(JobError::Unchecked(id.into(), silent));
                }
                _ => return Err(JobError::Unidentified(id.into())),
            }
        };
        if !stop(pid, container.as_ref()).map_err(|error| JobError::StopFailed(id.into(), error))? {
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

    #[cfg(unix)]
    #[test]
    fn process_identity_container_client_exit_is_not_the_commands_exit() {
        use ouro_sandbox::BackendKind;
        for (container, recorded, running) in [
            (true, None, None),
            (true, None, Some(true)),
            (true, None, Some(false)),
            (true, Some(7), Some(true)),
            (false, None, None),
        ] {
            let look: LookInside = match running {
                None => |_| None,
                Some(true) => |_| Some(true),
                Some(false) => |_| Some(false),
            };
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
            let child = std::process::Command::new("/bin/sh")
                .args(["-c", "exit 137"])
                .spawn()
                .unwrap();
            let pid = child.id();
            store
                .register_job(&NewJob {
                    job_id: "job-client".into(),
                    pid,
                    pgid: None,
                    start_time_ns: 0,
                    start_unix_us: None,
                    command: "synthetic".into(),
                    sandbox_profile: if container {
                        "container-docker:test"
                    } else {
                        "none:test"
                    }
                    .into(),
                    log_path: "out.log".into(),
                })
                .unwrap();
            if let Some(code) = recorded {
                std::fs::create_dir(dir.path().join("job-client")).unwrap();
                std::fs::write(exit_file(dir.path(), "job-client"), code.to_string()).unwrap();
            }
            let finish = wait_here("job-client");
            finish_waited(
                &store,
                dir.path(),
                "job-client",
                Detached {
                    pid,
                    pgid: pid,
                    backend: BackendKind::Unsandboxed,
                    fell_back: false,
                    child,
                    container: container.then(|| ContainerHandle {
                        runtime: ContainerRuntime::Docker,
                        name: "synthetic-not-created".into(),
                    }),
                },
                &finish,
                look,
            );
            let job = store.get_job("job-client").unwrap().unwrap();
            if container && recorded.is_none() && running != Some(false) {
                assert_eq!(job.status, JobStatus::Running);
                let mut jobs =
                    JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
                jobs.container_running = look;
                assert!(jobs.reconcile_with(|_| Ok(None)).unwrap().is_empty());
                assert!(matches!(
                    jobs.kill_with(
                        "job-client",
                        |_| Ok(None),
                        |_, _| Err(std::io::ErrorKind::TimedOut.into())
                    ),
                    Err(JobError::Unchecked(..) | JobError::StopFailed(..))
                ));
                assert_eq!(store.running_job_count().unwrap(), 1);
                if running == Some(true) {
                    let (killed, stopped) = jobs
                        .kill_with(
                            "job-client",
                            |_| Ok(None),
                            |pid, container| {
                                assert_eq!(pid, None, "its client has gone");
                                assert_eq!(container.unwrap().name, "ouro-job-client");
                                Ok(true)
                            },
                        )
                        .unwrap();
                    assert_eq!((killed.status, stopped), (JobStatus::Killed, true));
                } else {
                    jobs.container_running = |_| Some(false);
                    let dead = jobs.reconcile_with(|_| Ok(None)).unwrap();
                    assert_eq!(dead, ["job-client"]);
                }
            } else {
                assert_eq!(
                    (job.status, job.exit_code),
                    (JobStatus::Exited, recorded.or(Some(137)))
                );
            }
            assert!(!waits_here("job-client"));
        }
    }

    /// A command can end between the look at its exit file and the look at its process.
    #[test]
    fn a_job_that_ends_while_it_is_looked_at_keeps_its_exit_code() {
        for by_status in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
            store
                .register_job(&NewJob {
                    job_id: "job-ends".into(),
                    pid: 2_000_000_000,
                    pgid: None,
                    start_time_ns: 42,
                    start_unix_us: Some(42),
                    command: "synthetic".into(),
                    sandbox_profile: "none:test".into(),
                    log_path: "out.log".into(),
                })
                .unwrap();
            let jobs = JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
            std::fs::create_dir(dir.path().join("job-ends")).unwrap();
            let ends = |_| {
                std::fs::write(exit_file(dir.path(), "job-ends"), "7").unwrap();
                Ok(None)
            };
            if by_status {
                jobs.status_with("job-ends", ends).unwrap();
            } else {
                assert!(jobs.reconcile_with(ends).unwrap().is_empty());
            }
            let job = store.get_job("job-ends").unwrap().unwrap();
            assert_eq!((job.status, job.exit_code), (JobStatus::Exited, Some(7)));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn process_identity_unknown_keeps_ownership_and_finishes_from_its_exit_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        store
            .register_job(&NewJob {
                job_id: "job-unknown".into(),
                pid: 2_000_000_000,
                pgid: None,
                start_time_ns: 42,
                start_unix_us: None,
                command: "synthetic".into(),
                sandbox_profile: "container-docker:identity".into(),
                log_path: "out.log".into(),
            })
            .unwrap();
        let mut jobs = JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
        jobs.container_running = |_| None;
        let live = |_| {
            Ok(Some(ProcInfo {
                start_token: 43,
                start_unix_us: Some(43),
                zombie: false,
            }))
        };
        assert!(jobs.reconcile_with(live).unwrap().is_empty());
        assert_eq!(
            jobs.status_with("job-unknown", live).unwrap().status,
            JobStatus::Running
        );
        assert!(matches!(
            jobs.kill_with("job-unknown", live, |_, _| panic!(
                "not known to be its own"
            )),
            Err(JobError::Unchecked(..))
        ));
        assert_eq!(store.running_job_count().unwrap(), 1);
        std::fs::create_dir(dir.path().join("job-unknown")).unwrap();
        std::fs::write(exit_file(dir.path(), "job-unknown"), "7").unwrap();
        assert!(jobs.reconcile_with(live).unwrap().is_empty());
        let job = jobs.status_with("job-unknown", live).unwrap();
        assert_eq!((job.status, job.exit_code), (JobStatus::Exited, Some(7)));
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
                    start_unix_us: Some(42),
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
                if pid == 5 {
                    store
                        .set_job_status("job-05", 1, JobStatus::Exited, Some(9))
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
                if pid == 3 {
                    return Ok(None);
                }
                Ok(Some(ProcInfo {
                    start_token: if pid == 1 { 43 } else { 42 },
                    zombie: pid == 2,
                    start_unix_us: Some(if pid == 1 { 43 } else { 42 }),
                }))
            })
            .unwrap();
        assert_eq!(checked.into_inner(), (1..=50).collect::<Vec<_>>());
        assert_eq!(dead, ["job-01", "job-02"]);
        let exited = store.get_job("job-03").unwrap().unwrap();
        assert_eq!(
            (exited.status, exited.exit_code),
            (JobStatus::Exited, Some(7))
        );
        assert_eq!(store.get_job("job-05").unwrap().unwrap().exit_code, Some(9));
        assert_eq!(store.running_job_count().unwrap(), 48);
    }

    /// A command knows where its exit file is, and may write a number there and carry on.
    #[cfg(unix)]
    #[test]
    fn a_live_job_with_a_number_in_its_exit_file_still_runs_and_can_be_stopped() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        let jobs = JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exec sleep 60"])
            .process_group(0)
            .spawn()
            .unwrap();
        let info = inspect_process(child.id()).unwrap().unwrap();
        let register = |id: &str, start_time_ns| {
            store
                .register_job(&NewJob {
                    job_id: id.into(),
                    pid: child.id(),
                    pgid: Some(child.id()),
                    start_time_ns,
                    start_unix_us: info.start_unix_us.filter(|_| start_time_ns != 0),
                    command: "synthetic".into(),
                    sandbox_profile: "none:test".into(),
                    log_path: "out.log".into(),
                })
                .unwrap();
            std::fs::create_dir(dir.path().join(id)).unwrap();
            std::fs::write(exit_file(dir.path(), id), "7").unwrap();
        };
        register("job-early", token(info.start_token));
        // Nothing says whose process it is when its start was never kept, so its exit file is believed.
        register("job-unproven", 0);
        assert!(jobs.reconcile().unwrap().is_empty());
        let status = |id: &str| jobs.status(id).unwrap().status;
        assert_eq!(status("job-early"), JobStatus::Running);
        assert_eq!(status("job-unproven"), JobStatus::Exited);
        let killed = jobs.kill("job-early").unwrap();
        assert_eq!(killed.status, JobStatus::Killed);
        assert!(!child.wait().unwrap().success());
    }

    #[test]
    fn a_container_runtime_that_does_not_answer_is_asked_once_at_start() {
        thread_local!(static ASKED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        for id in ["job-a", "job-b", "job-c"] {
            store
                .register_job(&NewJob {
                    job_id: id.into(),
                    pid: 2_000_000_000,
                    pgid: None,
                    start_time_ns: 42,
                    start_unix_us: Some(42),
                    command: "synthetic".into(),
                    sandbox_profile: "container-docker:test".into(),
                    log_path: "out.log".into(),
                })
                .unwrap();
        }
        let mut jobs = JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
        jobs.container_running = |_| {
            ASKED.set(ASKED.get() + 1);
            None
        };
        assert!(jobs.reconcile_with(|_| Ok(None)).unwrap().is_empty());
        assert_eq!(ASKED.get(), 1);
        assert_eq!(store.running_job_count().unwrap(), 3);
    }

    /// While `docker run` still fetches its image, there is no container to be found.
    #[test]
    fn a_container_job_ends_only_when_its_client_and_its_container_are_gone() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ArcStore::open_bundle(dir.path()).unwrap());
        store
            .register_job(&NewJob {
                job_id: "job-fetching".into(),
                pid: 2_000_000_000,
                pgid: None,
                start_time_ns: 0,
                start_unix_us: None,
                command: "synthetic".into(),
                sandbox_profile: "container-docker:test".into(),
                log_path: "out.log".into(),
            })
            .unwrap();
        let mut jobs = JobManager::new(store.clone(), Arc::new(Sandbox::detect()), dir.path());
        jobs.container_running = |_| Some(false);
        let failed = |_| Err(std::io::ErrorKind::WouldBlock.into());
        // Its start was never kept, so nothing says whether this is the client.
        let unproven = |_| {
            Ok(Some(ProcInfo {
                start_token: 43,
                zombie: false,
                start_unix_us: Some(43),
            }))
        };
        assert!(jobs.reconcile_with(failed).unwrap().is_empty());
        assert!(jobs.reconcile_with(unproven).unwrap().is_empty());
        for look in [&failed as &dyn Fn(u32) -> Look, &unproven] {
            let job = jobs.status_with("job-fetching", look).unwrap();
            assert_eq!(job.status, JobStatus::Running);
        }
        let dead = jobs.reconcile_with(|_| Ok(None)).unwrap();
        assert_eq!(dead, ["job-fetching"]);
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
                    start_unix_us: (start_time_ns != 0).then_some(start_time_ns),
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
                start_unix_us: (start_token != 0).then_some(start_token),
            }))
        };
        let failed = |_| Err(std::io::ErrorKind::WouldBlock.into());
        register("job-kept", 42);
        assert!(jobs.reconcile_with(failed).unwrap().is_empty());
        assert_eq!(
            jobs.status_with("job-kept", failed).unwrap().status,
            JobStatus::Running
        );
        let no_signal = |_: Option<u32>, _: Option<&ContainerHandle>| -> std::io::Result<bool> {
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
        let info = inspect_process(own).unwrap().unwrap();
        let started = info.start_token;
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
                    start_unix_us: info.start_unix_us.map(|_| start_time_ns),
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
}
