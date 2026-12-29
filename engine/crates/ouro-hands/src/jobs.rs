//! Background jobs that survive daemon restarts. Every job is registered in the `ouro-arc`
//! SQLite WAL (pid, process group, start-time token, log path) before this call returns, and
//! its process leads its own group, so a restarted daemon re-attaches to live jobs, finalizes
//! the ones that finished while it was down and marks only genuinely vanished ones `dead`.

use ouro_arc::{ArcError, ArcStore, JobRecord, JobStatus, NewJob};
use ouro_core::{OsRng, random_hex};
use ouro_sandbox::{
    CommandSpec, ContainerHandle, ContainerRuntime, ProcInfo, Sandbox, SandboxError, SandboxSpec,
    booted_at, inspect_process, kill_tree, open_plain,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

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

/// A read-only observation of a local job. A live group says nothing about what the script did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobProcess {
    Running,
    Frozen,
    Missing,
    Unknown,
}

/// One process table per scan or report, not one `ps` per watch. The registered shell waits
/// for the command and writes its exit code, so its state alone cannot tell us about the job.
#[derive(Default)]
pub struct JobGroups(OnceLock<Option<HashMap<u32, Group>>>);

#[derive(Default)]
struct Group {
    leader: bool,
    stopped: bool,
    other: bool,
}

impl JobGroups {
    fn read() -> Option<HashMap<u32, Group>> {
        let output = std::process::Command::new("ps")
            .args(["-A", "-o", "pid=,pgid=,stat="])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Self::groups(std::str::from_utf8(&output.stdout).ok()?)
    }

    fn groups(table: &str) -> Option<HashMap<u32, Group>> {
        let mut groups = HashMap::<u32, Group>::new();
        for line in table.lines() {
            let mut columns = line.split_whitespace();
            let pid: u32 = columns.next()?.parse().ok()?;
            let pgid: u32 = columns.next()?.parse().ok()?;
            let state = columns.next()?.chars().next()?;
            if state != 'Z' {
                let group = groups.entry(pgid).or_default();
                group.leader |= pid == pgid;
                group.stopped |= matches!(state, 'T' | 't');
                group.other |= !matches!(state, 'T' | 't');
            }
        }
        Some(groups)
    }

    /// For a job just checked by `JobManager::status` during the scheduler's scan.
    pub fn group(&self, job: &JobRecord) -> JobProcess {
        if job.status != JobStatus::Running {
            return JobProcess::Missing;
        }
        if !cfg!(unix)
            || job.start_time_ns == 0
            || job.pgid != Some(job.pid)
            || container_of(job).is_some()
        {
            return JobProcess::Unknown;
        }
        match self
            .0
            .get_or_init(Self::read)
            .as_ref()
            .and_then(|g| g.get(&job.pid))
        {
            Some(group) if group.leader && !group.other => JobProcess::Frozen,
            Some(group) if group.leader && !group.stopped => JobProcess::Running,
            _ => JobProcess::Unknown,
        }
    }

    /// Unlike `status`, displaying a watch must never reconcile jobs or update the registry.
    pub fn observe(&self, job: &JobRecord) -> JobProcess {
        if job.status != JobStatus::Running {
            return JobProcess::Missing;
        }
        match inspect_process(job.pid) {
            None if ouro_core::turn::is_os_pid_alive(job.pid) => JobProcess::Unknown,
            None => JobProcess::Missing,
            Some(p)
                if p.zombie
                    || (job.start_time_ns != 0 && token(p.start_token) != job.start_time_ns) =>
            {
                JobProcess::Missing
            }
            Some(_) => self.group(job),
        }
    }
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
    fn alive(&self, inspect: impl Fn(u32) -> Option<ProcInfo>) -> impl Fn(&JobRecord) -> bool {
        let elsewhere = self.store.elsewhere();
        move |job| {
            elsewhere(job.machine_id.as_deref())
                || inspect(job.pid).is_some_and(|info| {
                    !info.zombie
                        && (job.start_time_ns == 0 || token(info.start_token) == job.start_time_ns)
                })
        }
    }

    /// Re-attaches after a restart. Live jobs stay `running`; finished ones take their recorded
    /// exit code; the rest become `dead`. Returns the ids marked dead.
    pub fn reconcile(&self) -> Result<Vec<String>, JobError> {
        self.reconcile_with(inspect_process)
    }

    fn reconcile_with(
        &self,
        inspect: impl Fn(u32) -> Option<ProcInfo>,
    ) -> Result<Vec<String>, JobError> {
        let alive = self.alive(inspect);
        let mut missing = HashMap::new();
        for job in self.store.list_jobs(Some(JobStatus::Running))? {
            if !alive(&job) && !self.finalize(&job)? {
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
    /// shell also records its exit code so a restarted daemon can recover it.
    pub(crate) fn shell_command(
        &self,
        session: &str,
        command: &str,
        cwd: &Path,
        exit: Option<&Path>,
    ) -> Result<CommandSpec, JobError> {
        // Only the agent's command gets normal checkout modes. The job's outer shell
        // keeps the daemon's mask when it writes the exit file.
        const RUN: &str = r#"umask 022 && exec /bin/sh -c "$1""#;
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
        let id = self.store.shell_session_id(session)?;
        cmd.env.push(("OURO_SESSION_ID".into(), id));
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
        let id = format!("job-{}", random_hex(&OsRng, 6));
        let job_dir = self.dir.join(&id);
        ouro_core::private_files::create_dir(&self.dir).map_err(|e| JobError::Io(e.to_string()))?;
        let log = job_dir.join("out.log");
        let exit = exit_file(&self.dir, &id);
        let mut cmd = self.shell_command(session, command, cwd, Some(&exit))?;
        std::fs::create_dir_all(&job_dir).map_err(|e| JobError::Io(e.to_string()))?;
        let mut spec = spec.clone();
        for (file, writes) in [(&exit, true), (&log, cfg!(target_os = "linux"))] {
            ouro_core::private_files::create_file(file).map_err(|e| JobError::Io(e.to_string()))?;
            if writes {
                spec = spec.writes(file);
            }
        }
        cmd.container_name = Some(format!("ouro-{id}"));
        let mut detached = self.sandbox.spawn_detached(&spec, &cmd, &log)?;
        let token = inspect_process(detached.pid).map_or(0, |i| token(i.start_token));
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
            return Err(e.into());
        }
        let store = Arc::clone(&self.store);
        let dir = self.dir.clone();
        let job_id = id.clone();
        std::thread::spawn(move || {
            let status = detached.child.wait().ok();
            let code =
                read_exit(&dir, &job_id).or_else(|| status.and_then(ouro_sandbox::exit_code));
            if let Ok(Some(job)) = store.get_job(&job_id)
                && job.status == JobStatus::Running
            {
                let _ = store.set_job_status(&job_id, job.generation, JobStatus::Exited, code);
            }
        });
        Ok(id)
    }

    /// The job's record, refreshed first when it claims to run but the process is gone.
    pub fn status(&self, id: &str) -> Result<JobRecord, JobError> {
        let mut job = self
            .store
            .get_job(id)?
            .ok_or_else(|| JobError::Unknown(id.into()))?;
        let alive = self.alive(inspect_process);
        if job.status == JobStatus::Running && !alive(&job) {
            let _ = self.finalize(&job);
            self.store
                .mark_orphans_dead(&|j| j.job_id != id || alive(j))?;
            job = self
                .store
                .get_job(id)?
                .ok_or_else(|| JobError::Unknown(id.into()))?;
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

    pub fn list(&self) -> Result<Vec<JobRecord>, JobError> {
        Ok(self.store.list_jobs(None)?)
    }

    /// Kills the whole process tree and records `killed`; a finished job is left as it ended.
    pub fn kill(&self, id: &str) -> Result<JobRecord, JobError> {
        let job = self.status(id)?;
        if job.status != JobStatus::Running {
            return Ok(job);
        }
        if let Some(machine) = job.machine_id.as_deref()
            && self.store.elsewhere()(Some(machine))
        {
            return Err(JobError::Elsewhere(id.into(), machine.into()));
        }
        // Record first so the monitor thread cannot relabel the death as an ordinary exit.
        let _ = self
            .store
            .set_job_status(id, job.generation, JobStatus::Killed, None);
        kill_tree(job.pid, container_of(&job).as_ref());
        self.status(id)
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
                    return None;
                }
                if pid == 4 {
                    register(51);
                    store
                        .set_job_status("job-04", 1, JobStatus::Running, None)
                        .unwrap();
                    return None;
                }
                Some(ProcInfo {
                    start_token: if pid == 1 { 43 } else { 42 },
                    zombie: pid == 2,
                })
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
}
