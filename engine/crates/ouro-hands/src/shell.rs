//! The built-in shell: `shell` (foreground or `background: true`), `job_status`, `job_kill`.
//! Family turns act as the owner, so their commands run as the owner's own terminal runs them.
//! Everyone else's run in `ouro-sandbox`; when the host cannot enforce the profile the tool returns
//! the typed refusal and runs nothing.

use crate::alarms::{Names, Wakes};
use crate::fs::{Access, Place, contain, reach};
use crate::jobs::{JobError, JobManager, START_AS, mode};
use ouro_arc::JobRecord;
use ouro_core::exec::{Alive, MAX_SHELL_TIMEOUT_MS};
use ouro_core::outside::Words;
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, Effect, SystemClock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust,
};
use ouro_sandbox::{
    Apart, Asked, Ended, GUEST_PROGRAMS, Limits, RunOutput, Sandbox, SandboxSpec, Stands,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// The most `timeout_ms` can ask for in a sandbox that otherwise stops a command at `default_ms`.
fn cap_ms(default_ms: u64) -> u64 {
    default_ms.max(MAX_SHELL_TIMEOUT_MS)
}

/// Where a command's words come from, as their mark says.
pub const COMMAND_OUTPUT: &str = "a command's output";

/// The longest a `shell` call with `input` holds its turn under the default limits; 0 when its
/// command runs in the background.
pub fn held_ms(input: &Value) -> u64 {
    let background = input["background"].as_bool().unwrap_or(false);
    if background || !matches!(crate::monitor::Request::parse(input), Ok(None)) {
        return 0;
    }
    let default_ms = Limits::default().timeout_ms;
    let asked = input["timeout_ms"].as_u64();
    asked.map_or(default_ms, |ms| ms.clamp(1, cap_ms(default_ms)))
}

/// The lines that open stdout and stderr in a saved full output.
const STDERR_HEADER: &str = "--- stderr ---";

/// How long a command that was asked for may wait for its process.
// 10 s: slugger-mini, 2026-12-31, an estimate; a process starts in well under one on an idle Mac.
const TAKEN_UP_WITHIN: Duration = Duration::from_secs(10);

/// How long one may take to end once its time is up or it was told to stop.
// 10 s: slugger-mini, 2026-12-31, an estimate; stopping takes about two at most.
const ENDED_WITHIN: Duration = Duration::from_secs(10);

/// A saved full output after scrubbing: how many lines it has and where stderr starts.
struct SavedOutput {
    lines: usize,
    stderr_from: Option<usize>,
}

/// Ends what a job says of its chat when somebody there asked for it themselves.
const OWN_JOB: &str = ":own";

/// `4 MiB`, `64 KiB` or `100 bytes`.
fn size(bytes: usize) -> String {
    if bytes >= 1 << 20 && bytes.is_multiple_of(1 << 20) {
        format!("{} MiB", bytes >> 20)
    } else if bytes >= 1024 && bytes.is_multiple_of(1024) {
        format!("{} KiB", bytes >> 10)
    } else {
        format!("{bytes} bytes")
    }
}

/// What a sandboxed turn is told when its command fails. A refusal reads differently in every program
/// (or not at all), so this states the limits instead of guessing from the output.
fn if_blocked(guest: bool, editors: bool) -> Value {
    let mut told = limits(guest, editors);
    // In an editor `psyche` could be a folder of the project's own.
    if !guest && !editors {
        told["psyche"] = json!("yours to change, from a Family turn, such as your heartbeat");
    }
    told
}

/// What the sandbox lets such a turn do, by system.
fn limits(guest: bool, editors: bool) -> Value {
    if cfg!(windows) {
        return json!({
            "by": "the Windows shell sandbox",
            "why": "AppContainer commands can run system programs but cannot open bundle files or use the network",
            "fix": "use read_file or write_file for files this turn can reach; run commands in the foreground at the bundle root",
        });
    }
    let mut told = json!({
        "by": "the shell sandbox",
        "why": "only Family turns (the owner and their family) run outside it; this one reads system files and the workspace (with Friend trust, of the agent's bundle only `skills`, the files sent in that chat and what the owner opened to it), writes what in the workspace isn't the owner's (such as `habits`, `hooks.json` and `friends`), can't remove or rename a folder it was given, only change what is in it, and has no network or keychain; one with Friend trust makes no symbolic links or named pipes",
        "fix": "write to $TMPDIR (in the agent's bundle, the only place to write with Friend trust) or a workspace folder that isn't the owner's, without the network; use `schedule_task` for work that repeats; or have the owner ask in their own chat",
    });
    if editors {
        told["why"] = json!(
            "only a session started with `--trust family` runs outside it; this one reads system files and the open folder, writes only $TMPDIR, and has no network or keychain"
        );
        let build = match (guest, cfg!(target_os = "macos")) {
            (true, true) => "",
            (false, true) => {
                " to build or test, copy it to $TMPDIR and work there without the network, after `export DEVELOPER_DIR=/Library/Developer/CommandLineTools`;"
            }
            (_, false) => {
                " to build or test, copy it to $TMPDIR and work there, with the system's own tools and no network;"
            }
        };
        told["fix"] = json!(format!(
            "change the project's files with the file tools;{build} leave a commit to the owner, who can also start the session with `ouro-v2 acp-serve --trust family`"
        ));
    }
    if guest && cfg!(target_os = "macos") {
        // Not every macOS ships all of them.
        let here = |name: &&&str| {
            ["/bin", "/usr/bin", "/sbin"]
                .iter()
                .any(|dir| Path::new(dir).join(name).exists())
        };
        told["programs"] = json!(GUEST_PROGRAMS.iter().filter(here).collect::<Vec<_>>());
        told["scripts"] = json!("run one as `sh script.sh`, not `./script.sh`");
    }
    told
}

pub(crate) fn watch_failure(
    id: &str,
    why: &str,
    stop: Result<(JobRecord, bool), JobError>,
) -> String {
    let outcome = match stop {
        Ok((_, true)) => "it was stopped".to_string(),
        Ok((job, false)) => format!("its status is `{}`", job.status.as_str()),
        Err(error) => format!("it may still be running: {error}"),
    };
    format!("Could not watch job `{id}`: {why}; {outcome}")
}

/// How the foreground commands of a turn run apart from the daemon ([`Apart`]).
pub struct RunsApart {
    /// What starts one: this program, given `run-command` and the command's folder.
    pub program: PathBuf,
    /// Where the folders are.
    pub dir: PathBuf,
    /// The turn's key.
    pub turn: String,
    pub asks: Arc<AsksApart>,
}

/// What a process keeps of the commands it has running apart from it.
pub struct AsksApart {
    leaves: Box<dyn Fn() -> bool + Send + Sync>,
    waits: AtomicUsize,
    /// Whether it has ended them all. Held while one is asked for, so none is missed.
    over: Mutex<bool>,
}

impl AsksApart {
    /// `leaves` says whether this process is to end soon and another one goes on with its turns.
    pub fn new(leaves: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            leaves: Box::new(leaves),
            waits: AtomicUsize::new(0),
            over: Mutex::new(false),
        }
    }

    /// How many turns only wait for a command. This process can end meanwhile and cut nothing off.
    pub fn waiting(&self) -> usize {
        self.waits.load(Ordering::SeqCst)
    }

    /// Answers with what came of the command `wait` waits for. When this process is about to end,
    /// that is for the next one to read, so the turn stays where it is: a call it made now would be
    /// cut off. Only `cancel`, which stops the turn, has it go on.
    pub fn hears<T>(&self, cancel: &CancelToken, wait: impl FnOnce() -> T) -> T {
        struct Waits<'a>(&'a AtomicUsize);
        impl Drop for Waits<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let waits = || {
            self.waits.fetch_add(1, Ordering::SeqCst);
            Waits(&self.waits)
        };
        let waiting = waits();
        let out = wait();
        // Counted out before it looks: a turn that goes on is never taken for one that waits.
        drop(waiting);
        let since = Instant::now();
        // Bounded once they are all ended, in case something waits for this turn before the process
        // ends. None starts apart any more then.
        let over = || since.elapsed() < ENDED_WITHIN && *self.over();
        let stays = || !cancel.is_cancelled() && ((self.leaves)() || over());
        if stays() {
            let _waiting = waits();
            while stays() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        out
    }

    /// Ends every command whose folder is in `dir`. From now on this process has none run apart, and
    /// no turn hears what came of one: nobody goes on with them.
    pub fn end_all(&self, dir: &Path) {
        *self.over() = true;
        Apart::discard_all(dir);
    }

    fn over(&self) -> MutexGuard<'_, bool> {
        self.over.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Whether, and how, a turn's commands run apart.
pub type ApartFor = Arc<dyn Fn(&ToolContext) -> Option<RunsApart> + Send + Sync>;

pub struct ShellTools {
    place: Place,
    spec: SandboxSpec,
    sandbox: Arc<Sandbox>,
    jobs: Arc<JobManager>,
    redactor: Arc<SecretRedactor>,
    overflow_dir: Option<PathBuf>,
    apart: Option<ApartFor>,
    cancel: CancelToken,
    clock: Arc<dyn Clock>,
    is_card: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    wakes: Arc<Wakes>,
}

impl ShellTools {
    /// `spec` is the sandbox profile commands below Family trust run under, to which each turn
    /// adds what of the workspace it may read and write (see [`Self::effective_spec`]).
    pub fn new(
        place: impl Into<Place>,
        spec: SandboxSpec,
        sandbox: Arc<Sandbox>,
        jobs: Arc<JobManager>,
    ) -> Self {
        Self {
            place: place.into(),
            spec,
            sandbox,
            jobs,
            redactor: Arc::new(SecretRedactor::new()),
            overflow_dir: None,
            apart: None,
            cancel: CancelToken::new(),
            clock: Arc::new(SystemClock),
            is_card: Arc::new(|_| false),
            wakes: Arc::new(|_, _| None),
        }
    }

    /// Attaches the daemon's [`SecretRedactor`] so stdout/stderr remain scrubbed under all
    /// trust levels, including unsandboxed `Trust::Family` shells.
    pub fn with_redactor(mut self, redactor: Arc<SecretRedactor>) -> Self {
        self.redactor = redactor;
        self
    }

    /// Where oversized output is saved in full.
    pub fn with_overflow_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.overflow_dir = Some(dir.into());
        self
    }

    /// Says which turns' commands run apart from the daemon. Without it none do.
    pub fn with_apart(mut self, apart: Option<ApartFor>) -> Self {
        self.apart = apart;
        self
    }

    /// The clock a monitored job's expiry is counted from.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Says which `track/slug`s are cards on the agent's desks, to find other alarms for one.
    pub fn with_cards(mut self, is_card: Arc<dyn Fn(&str) -> bool + Send + Sync>) -> Self {
        self.is_card = is_card;
        self
    }

    /// Says which other alarms only wake the job that set them.
    pub fn with_wakes(mut self, wakes: Arc<Wakes>) -> Self {
        self.wakes = wakes;
        self
    }

    pub fn jobs(&self) -> &Arc<JobManager> {
        &self.jobs
    }

    /// The [`SandboxSpec`] `ctx`'s turn runs under: none for Family, and for everyone else the
    /// workspace profile with the temp folder and what [`Place`] lets that turn read and write.
    pub fn effective_spec(&self, ctx: &ToolContext) -> SandboxSpec {
        if ctx.trust == Trust::Family {
            SandboxSpec {
                limits: self.spec.limits.clone(),
                ..SandboxSpec::unsandboxed("owner")
            }
        } else {
            let temp = self.place.temp(ctx);
            let mut spec = self.spec.clone().temp_dir(&temp);
            if ctx.trust.is_guest() {
                spec.guest = true;
                spec.profile = self.guest_jobs(ctx);
            }
            let (reads, lists) = self.place.readable(ctx);
            spec.read_paths.extend(reads);
            spec.list_paths.extend(lists);
            spec.write_paths.extend(self.place.writable(ctx));
            spec
        }
    }

    /// What a job says of the guest's turn that started it: whose work it is, or only the chat when
    /// the turn doesn't know, as every job did before jobs kept this.
    fn guest_jobs(&self, ctx: &ToolContext) -> String {
        let by = self.place.runs_for(ctx);
        let name = self.place.guest_name(ctx, by.as_ref());
        match by {
            Some(by) if by.agent.is_none() => name + OWN_JOB,
            // The chat comes along, so that stopping its guests' jobs finds this one too.
            Some(_) => format!("{name}:{}", self.place.guest_name(ctx, None)),
            None => name,
        }
    }

    /// Whether a guest's turn may see `job`: its chat started it, and not for somebody else there
    /// whom another agent asks for.
    fn is_shown(&self, job: &JobRecord, ctx: &ToolContext) -> bool {
        let (_, started) = job.sandbox_profile.split_once(':').unwrap_or_default();
        let chat = self.place.guest_name(ctx, None);
        let by = self.place.runs_for(ctx);
        let mine = self.place.guest_name(ctx, by.as_ref());
        // The chat's own people see each other's.
        started == chat || started.split(':').next() == Some(mine.as_str())
    }

    /// Runs a `shell` call. A foreground command that fails, times out or is cancelled through
    /// `cancel` is an error result that still carries every field of the structured body.
    fn run(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<ToolOutcome, String> {
        let a = &call.input;
        let monitor = crate::monitor::Request::parse(a)?;
        let command = a
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or("`command` (non-empty string) is required")?;
        if let Some(why) = crate::vault_pipe::refusal(command, ctx.trust, self.place.bundle_path())
        {
            return Err(why);
        }
        let named = a.get("cwd").and_then(Value::as_str);
        let cwd = match named.filter(|c| !c.trim().is_empty()) {
            Some(c) => ouro_sandbox::canonical(&reach(&self.place, c, ctx, Access::Read)?)
                .map_err(|e| format!("`cwd` {c}: {e}"))?,
            None => {
                ouro_sandbox::canonical(&self.place.root(ctx.trust)?).map_err(|e| e.to_string())?
            }
        };
        let mut spec = self.effective_spec(ctx);
        if let Some(ms) = ouro_core::given(a, "timeout_ms").and_then(Value::as_u64) {
            spec = spec.timeout_ms(ms.clamp(1, cap_ms(self.spec.limits.timeout_ms)));
        }
        if let Some(monitor) = monitor {
            let id = self
                .jobs
                .start(&spec, command, &cwd, ctx)
                .map_err(|e| e.to_string())?;
            let cwd = cwd.to_string_lossy();
            let now_ms = self.clock.now_ms();
            return match monitor.register(
                self.jobs.store(),
                ctx,
                &Names {
                    redactor: &self.redactor,
                    is_card: &*self.is_card,
                    wakes: &*self.wakes,
                },
                now_ms,
                &id,
                command,
                &cwd,
                self.place.runs_for(ctx),
            ) {
                Ok(mut body) => {
                    body["sandbox"] = json!(self.sandbox_now(&id));
                    Ok(ToolOutcome::ok(body.to_string()).with_words(Words::Own))
                }
                Err(e) => Err(watch_failure(&id, &e, self.jobs.kill_if_running(&id))),
            };
        }
        if a.get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let key = ctx.action_key.as_deref();
            let planned = key.and_then(|key| key.strip_prefix(START_AS));
            let planned = planned.and_then(|id| id.lines().next());
            let id = self
                .jobs
                .start_as(planned, &spec, command, &cwd, ctx)
                .map_err(|e| e.to_string())?;
            return Ok(ToolOutcome::ok(
                json!({
                    "job_id": id,
                    "sandbox": self.sandbox_now(&id),
                    "note": "running in the background; check it with job_status, stop it with job_kill, or start it with wake_on to be woken instead"
                })
                .to_string(),
            )
            .with_words(Words::Own));
        }
        let limit = Some(spec.limits.timeout_ms);
        let cmd = self
            .jobs
            .shell_command(ctx, limit, command, &cwd, None)
            .map_err(|e| e.to_string())?;
        // A guest can't open what is saved for the agent, so none of theirs is.
        let saved = self.overflow_dir.as_deref();
        let saved = saved.filter(|_| !ctx.trust.is_guest());
        // One that mustn't start is told so below.
        let may_start = cancel.may_start_command().is_some();
        let apart = self.apart.as_ref().filter(|_| may_start);
        let apart = apart.and_then(|apart| apart(ctx));
        if let Some(apart) = apart {
            let asked = Asked {
                turn: apart.turn.clone(),
                session: ctx.session_id.clone(),
                call: call.id.clone(),
                spec: spec.clone(),
                command: cmd.clone(),
                capabilities: self.sandbox.capabilities().clone(),
                overflow_dir: saved.map(Path::to_path_buf),
            };
            if let Some(command) = start_apart(&apart, &asked, cancel) {
                let guest = ctx.trust.is_guest();
                let (place, redactor) = (&self.place, &self.redactor);
                let asks = &apart.asks;
                return Ok(wait_for(
                    &command, &asked, asks, guest, cancel, place, redactor,
                ));
            }
        }
        let out = self
            .sandbox
            .run(&spec, &cmd, cancel, saved)
            .map_err(|e| format!("{}: {e}", e.code()))?;
        let guest = ctx.trust.is_guest();
        let (place, redactor) = (&self.place, &self.redactor);
        Ok(told(out, &spec, guest, cancel, place, redactor))
    }

    /// The sandbox a job just started in. The job runs even when this can't be read, so its id is
    /// always given: a caller told only of an error starts it twice.
    fn sandbox_now(&self, id: &str) -> String {
        match self.jobs.status(id) {
            Ok(job) => mode(&job.sandbox_profile),
            Err(why) => format!("unknown: {why}"),
        }
    }

    fn show_job(&self, job: &JobRecord, guest: bool, tail_bytes: usize) -> ToolOutcome {
        let mut body = self.jobs.describe(job, tail_bytes);
        let log = std::fs::symlink_metadata(&job.log_path);
        if log.is_ok_and(|log| log.is_file() && log.len() > tail_bytes as u64) {
            body["log_note"] = json!("`log_tail` is only the end of the job's output");
            if !guest {
                body["full_log"] = json!(job.log_path);
            }
        }
        if job.exit_code.is_some_and(|code| code != 0) && !job.sandbox_profile.starts_with("none:")
        {
            body["if_blocked"] = if_blocked(guest, self.place.is_editors());
        }
        ToolOutcome::ok(self.redactor.redact(&body.to_string()))
    }

    /// The job a call names. A guest's turn finds only those [`Self::is_shown`] lets it see.
    fn job(&self, a: &Value, ctx: &ToolContext) -> Result<JobRecord, String> {
        let id = a.get("job_id").and_then(Value::as_str);
        let id = id.ok_or("`job_id` (string) is required")?;
        let job = self.jobs.status(id).map_err(|e| e.to_string())?;
        if ctx.trust.is_guest() && !self.is_shown(&job, ctx) {
            return Err(JobError::Unknown(id.into()).to_string());
        }
        Ok(job)
    }
}

/// What the agent reads when nobody can say how far a command came.
const UNKNOWN: &str = "interrupted: what ran this command was ended, so it may or may not have finished. If it changes anything, check whether it did before you call it again.";

/// Waits for `command`, which this daemon or one that is gone started for a call of this turn, and
/// answers with what came of it. It never starts one. Cancelling the turn stops it, and it stands
/// still while the turn does. One whose end
/// nobody can read is discarded, so that what it printed doesn't stay unscrubbed.
pub fn wait_for(
    command: &Apart,
    asked: &Asked,
    asks: &AsksApart,
    guest: bool,
    cancel: &CancelToken,
    place: &Place,
    redactor: &SecretRedactor,
) -> ToolOutcome {
    // Its full output is scrubbed and measured only after that, by the process that tells the turn.
    match asks.hears(cancel, || end_of(command, asked, cancel)) {
        // One that was stopped for being late was not stopped by the turn.
        Ok(Ok(out)) if !out.cancelled || cancel.is_cancelled() || cancel.commands_must_end() => {
            told(out, &asked.spec, guest, cancel, place, redactor)
        }
        Ok(Err(why)) => ToolOutcome::error(why),
        unknown => {
            let _ = command.discard();
            ToolOutcome::error(unknown.err().unwrap_or_else(|| UNKNOWN.into()))
        }
    }
}

/// Waits for the end of `command`, or for the point where there is none to come, and then says why.
fn end_of(command: &Apart, asked: &Asked, cancel: &CancelToken) -> Result<Ended, String> {
    let limit = Duration::from_millis(asked.spec.limits.timeout_ms);
    // As long as the two waits below and the clean-up after them can take.
    let most = limit.max(TAKEN_UP_WITHIN) + 3 * ENDED_WITHIN;
    let _within = cancel.within(most, Alive::Command);
    let since = Instant::now();
    let (mut stopped, mut stopped_at) = (false, since);
    let paused_before = cancel.paused_for();
    let mut still = None;
    loop {
        let paused = cancel.is_paused();
        // The first time too: it can stand still since before this daemon waited for it.
        if still != Some(paused) && command.pause(paused).is_ok() {
            still = Some(paused);
        }
        if paused {
            cancel.beat();
        }
        let waited = since.elapsed();
        let waited = waited.saturating_sub(cancel.paused_for().saturating_sub(paused_before));
        let stands = command.stands();
        let late = match stands {
            Stands::Ended(ended) => return Ok(ended),
            Stands::Lost => {
                command.stop_rest();
                return Err(UNKNOWN.into());
            }
            Stands::Waits => waited >= TAKEN_UP_WITHIN,
            // It keeps its own time, so this is only for one that has stopped working.
            Stands::Runs => waited >= limit + ENDED_WITHIN,
        };
        if !stopped && (late || cancel.is_cancelled() || cancel.commands_must_end()) {
            // From here on, what takes up a command that waits runs nothing.
            if let Err(e) = command.stop() {
                return Err(format!("{UNKNOWN} It couldn't be stopped: {e}"));
            }
            (stopped, stopped_at) = (true, Instant::now());
        } else if stopped && stopped_at.elapsed() >= ENDED_WITHIN {
            command.stop_rest();
            return Err(if stands == Stands::Waits {
                "interrupted: this command never started, so nothing of it ran. Call it again if you still want it.".into()
            } else {
                UNKNOWN.into()
            });
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Starts what was `asked` in a process of its own. `None` when that can't be done and nothing was
/// started, so it can run in this one.
fn start_apart(apart: &RunsApart, asked: &Asked, cancel: &CancelToken) -> Option<Apart> {
    let named = Sha256::digest(format!("{}\0{}", asked.turn, asked.call));
    let named: String = named[..16].iter().map(|b| format!("{b:02x}")).collect();
    let folder = apart.dir.join(named);
    let over = apart.asks.over();
    if *over {
        // Its folder is never there, and no turn hears that.
        return Some(Apart::at(folder));
    }
    if folder.exists() {
        // Of an earlier call with this id, whose step could not be saved.
        Apart::at(&folder).discard().ok()?;
    }
    let command = Apart::ask(&folder, asked).ok()?;
    let mut run = Command::new(&apart.program);
    run.arg("run-command")
        .arg(&folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    ouro_core::hooks::own_process_group(&mut run);
    // Whoever moved the folder away ended the command, which may have begun.
    let never_began = |command: Apart| match command.discard() {
        Ok(()) => None,
        Err(_) => Some(command),
    };
    let Ok(mut process) = run.spawn() else {
        return never_began(command);
    };
    drop(over);
    let since = Instant::now();
    while command.stands() == Stands::Waits
        && since.elapsed() < TAKEN_UP_WITHIN
        && !cancel.is_cancelled()
    {
        // An update can have put another version at this path, which may not know `run-command`.
        if !matches!(process.try_wait(), Ok(None)) && command.stands() == Stands::Waits {
            return never_began(command);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // Only so that it doesn't stay a zombie. The folder says how the command ended.
    std::thread::spawn(move || process.wait());
    Some(command)
}

/// What the agent reads of a command that ran under `spec`.
fn told(
    out: RunOutput,
    spec: &SandboxSpec,
    guest: bool,
    cancel: &CancelToken,
    place: &Place,
    redactor: &SecretRedactor,
) -> ToolOutcome {
    let stdout = redactor.redact(&out.stdout);
    let stderr = redactor.redact(&out.stderr);
    let full_output_note = out.overflow_artifact.as_deref().and_then(|path| {
        let cap = spec.limits.max_capture_bytes;
        settle_overflow(path, cap, &out.cut_streams, place, redactor)
    });
    let mut body = json!({
        "exit_code": out.exit_code,
        "stdout": stdout,
        "stderr": stderr,
        "timed_out": out.timed_out,
        "cancelled": out.cancelled,
        "output_truncated": out.stdout_truncated || out.stderr_truncated,
        "full_output": out.overflow_artifact.map(|p| p.to_string_lossy().into_owned()),
        "sandbox": mode(&out.backend),
    });
    if !spec.unsandboxed && out.exit_code != Some(0) {
        body["if_blocked"] = if_blocked(spec.guest, place.is_editors());
    }
    if out.timed_out {
        let more = if out.backend == "windows" {
            ""
        } else {
            " or run it with background: true"
        };
        body["note"] = json!(format!(
            "stopped at the {} ms time limit; raise timeout_ms (up to {MAX_SHELL_TIMEOUT_MS}){more}",
            spec.limits.timeout_ms
        ));
    } else if out.cancelled {
        body["note"] = json!(if cancel.is_cancelled() {
            "stopped because the turn was cancelled"
        } else if cancel.must_stop() {
            "stopped before it was done, because Ouro is stopping; part of it may have happened"
        } else {
            "stopped before it was done, because of what they just wrote; part of it may have happened"
        });
    }
    if out.backend == "windows" && body["output_truncated"] == true {
        body["full_output_note"] = json!("the rest wasn't kept; narrow the command's output");
    } else if guest && body["output_truncated"] == true {
        body["full_output_note"] = json!(
            "the rest wasn't kept; send long output to a file in $TMPDIR and read it in parts"
        );
    }
    if let Some(note) = full_output_note {
        body["full_output_note"] = json!(note);
    }
    ToolOutcome {
        content: body.to_string(),
        is_error: out.timed_out || out.cancelled || out.exit_code != Some(0),
        not_run: false,
        media: Vec::new(),
        words: Words::Unsaid,
    }
}

/// Scrubs the full output the sandbox saved raw, so a secret the inline output hides is not
/// kept on disk or shown by a later read_file range that splits it, and returns how to page
/// it when the file tools can reach it. The ends of `cut_streams` were not kept.
fn settle_overflow(
    path: &Path,
    cap: usize,
    cut_streams: &[String],
    place: &Place,
    redactor: &SecretRedactor,
) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let clean = redactor.redact(&text);
    if clean != text {
        std::fs::write(path, clean.as_bytes()).ok()?;
    }
    let saved = measure_saved_output(&clean);
    let resolved = contain(&place.root, &path.to_string_lossy()).ok()?;
    let root = place.root.canonicalize().ok()?;
    let rel = resolved
        .strip_prefix(&root)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    let stderr = saved
        .stderr_from
        .map(|line| format!(" and stderr from line {line}"))
        .unwrap_or_default();
    let (all, cut) = if cut_streams.is_empty() {
        ("All ", String::new())
    } else {
        (
            "",
            format!(
                " Only the first {} of {} was kept.",
                size(cap),
                cut_streams.join(" and ")
            ),
        )
    };
    Some(format!(
        "{all}{} lines of output are saved in `{rel}`, stdout from line 2{stderr}.{cut} Page through them with read_file (start_line -100 shows the last 100 lines) or search them with grep, path `{rel}`, rather than running the command again.",
        saved.lines
    ))
}

/// Measures a saved full output: its scrubbed lines and where stderr starts (the line after the
/// first stderr header, which follows stdout).
fn measure_saved_output(clean: &str) -> SavedOutput {
    let mut saved = SavedOutput {
        lines: 0,
        stderr_from: None,
    };
    for (i, line) in clean.lines().enumerate() {
        if saved.stderr_from.is_none() && i > 0 && line == STDERR_HEADER {
            saved.stderr_from = Some(i + 2);
        }
        saved.lines = i + 1;
    }
    saved
}

impl ToolExecutor for ShellTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let id = json!({
            "type": "object",
            "required": ["job_id"],
            "properties": {
                "job_id": {"type": "string", "description": "Job identifier returned by `shell` when started with `background: true`."}
            }
        });
        let in_shell = if cfg!(windows) {
            " in cmd"
        } else if Path::new("/bin/bash").exists() {
            " in bash"
        } else {
            " in sh"
        };
        let confinement = if cfg!(windows) {
            "it runs at the bundle root, in the foreground only, with no bundle files (use the file tools) and no network."
        } else {
            "it reaches only the workspace (read-only in editor sessions) and $TMPDIR, with no network. With Friend trust it reads only `skills`, open folders and their chat's files and, on a Mac, only everyday commands (no Python or Git)."
        };
        let shell_description = format!(
            "Run a shell command{in_shell}. Below Family trust {confinement} Shows {} characters per stream; the `full_output` file has up to {} (Own or Family trust only).",
            self.spec.limits.max_output_chars,
            size(self.spec.limits.max_capture_bytes)
        );
        vec![
            ToolDescriptor::new(
                "shell",
                shell_description,
                json!({
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": {"type": "string", "description": "Before a change that could cut you off (a restart, the network), `ouro-v2 undo-later \"<command that undoes it>\" --what \"<the change>\"` runs that in 5 minutes unless you run the `keep` it prints."},
                        "cwd": {"type": "string"},
                        "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MAX_SHELL_TIMEOUT_MS},
                        "background": {"type": "boolean", "description": "Returns a job_id at once; outlives a daemon restart."},
                        "repeatable": {"type": "boolean", "description": "Running it twice does no harm, so a new message won't stop it. Not for what a \"wait, don't\" should stop."},
                        "wake_on": {"type": "string", "enum": ["exit", "line"], "description": "Run it in the background and wake you when it exits (`exit`) or prints a line matching `match` (`line`), expires or crashes. Waiting costs no turn: block until one thing happens (`until ping -c1 host; do sleep 60; done`), or watch with a script that prints only what needs your decision and keeps what it last saw in a file, since a reboot starts it again from the top. To gather a burst into one wake pass `debounce_seconds`; to wake another chat, `target_sense` and `target_conversation_id`. `tune_watch` changes a watch's settings."},
                        "match": {"type": "string", "description": "The regex, for `line`."},
                        "prompt": {"type": "string", "description": "What to do when woken. Name a card (`track/slug`) instead of copying its state, which goes stale."},
                        "max_wakes": {"type": "integer", "description": "Default 1; then the job is stopped."},
                        "expires_in_minutes": {"type": "integer", "description": "Default 1440."},
                        "portable": {"type": "boolean", "description": "Another of your machines restarts it from the top if this one goes quiet. Only for a command that just reads, needs nothing of this machine's, still finds what it missed, and prints each event as its own distinct line."}
                    }
                }),
            )
            .with_effect(Effect::Consequential, false)
            .needing_for(
                "reading a vault item or a `cwd` outside the workspace",
                Trust::Family,
            )
            .needing_for("a private `cwd` other than this chat's own folder", Trust::Own)
            .with_repeatable()
            .with_outside(COMMAND_OUTPUT),
            ToolDescriptor::new(
                "job_status",
                "Show a background shell job: status (`running`, `exited`, `dead` or `killed`), exit code, PID, command and the recent log tail. `full_log` names the file with all of a longer log, except below Own trust.",
                id.clone(),
            )
            .with_outside("a background command's output"),
            ToolDescriptor::new(
                "job_kill",
                "Stop a background shell job and its process group. Returns the job and its recent log tail.",
                id,
            )
            .with_effect(Effect::Write, false)
            .in_chat()
            .with_outside("a background command's output"),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &self.cancel)
    }

    /// `cancel` is the turn's token: cancelling the turn stops a foreground command.
    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let result = match call.name.as_str() {
            "shell" => {
                let allowed = ctx.needs_friend("shell");
                allowed.and_then(|()| self.run(call, ctx, cancel))
            }
            "job_status" => {
                let job = self.job(&call.input, ctx);
                job.map(|job| self.show_job(&job, ctx.trust.is_guest(), 8000))
            }
            "job_kill" => ctx.needs_friend("job_kill").and_then(|()| {
                let job = self.jobs.kill(&self.job(&call.input, ctx)?.job_id);
                Ok(self.show_job(&job.map_err(|e| e.to_string())?, ctx.trust.is_guest(), 2000))
            }),
            other => Err(format!("unknown tool `{other}`")),
        };
        result.unwrap_or_else(ToolOutcome::error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_output_is_measured() {
        let raw = "--- stdout ---\none\ntwo\n--- stderr ---\noops\n";
        let saved = measure_saved_output(raw);
        assert_eq!(saved.lines, 5);
        assert_eq!(saved.stderr_from, Some(5));
        let quiet = "--- stdout ---\n\n--- stderr ---\n\n";
        assert_eq!(measure_saved_output(quiet).stderr_from, Some(4));
        assert_eq!(size(4 << 20), "4 MiB");
        assert_eq!(size(64 << 10), "64 KiB");
        assert_eq!(size(100), "100 bytes");
    }

    #[test]
    fn a_blocked_command_names_the_psyche_only_where_it_means_the_agents_own() {
        for (guest, editors, named) in [
            (false, false, true),
            (false, true, false),
            (true, false, false),
            (true, true, false),
        ] {
            let told = if_blocked(guest, editors);
            assert_eq!(told.get("psyche").is_some(), named, "{told}");
        }
    }
}
