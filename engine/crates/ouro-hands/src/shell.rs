//! The built-in shell: `shell` (foreground or `background: true`), `job_status`, `job_kill`.
//! Every command runs through `ouro-sandbox`; when the host cannot enforce the profile the tool
//! returns the typed refusal and runs nothing.

use crate::fs::contain;
use crate::jobs::JobManager;
use ouro_core::exec::MAX_SHELL_TIMEOUT_MS;
use ouro_core::policy::OwnerExecution;
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, Effect, SystemClock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust,
};
use ouro_sandbox::{CommandSpec, NetworkScope, Sandbox, SandboxSpec};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The lines that open stdout and stderr in a saved full output.
const STDOUT_HEADER: &str = "--- stdout ---";
const STDERR_HEADER: &str = "--- stderr ---";

/// A saved full output after scrubbing: how many lines it has, where stderr starts, and which
/// streams reached the sandbox's capture limit, so their ends were not kept.
struct SavedOutput {
    lines: usize,
    stderr_from: Option<usize>,
    cut_streams: Vec<&'static str>,
}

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

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let vars = ["USERPROFILE", "HOME"];
    #[cfg(not(windows))]
    let vars = ["HOME", "USERPROFILE"];
    vars.iter().find_map(|key| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
}

fn expand_tilde_cwd(raw: &str, home: Option<&std::path::Path>) -> Result<PathBuf, String> {
    if raw == "~" {
        let base = home.ok_or_else(|| "cannot expand `~`: HOME is not set".to_string())?;
        return Ok(base.to_path_buf());
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        let base = home.ok_or_else(|| format!("cannot expand `{raw}`: HOME is not set"))?;
        return Ok(base.join(rest));
    }
    Err(format!(
        "`{raw}` uses unsupported `~user` syntax; use `~/` or an absolute path"
    ))
}

/// Opt-in shell elevation applied ONLY when `ctx.trust == Trust::Family`.
/// Defaults to fail-closed (`NetworkScope::Deny`, no extra filesystem roots, the strict sandbox).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilyShellProfile {
    pub network: NetworkScope,
    pub extra_read_roots: Vec<PathBuf>,
    pub extra_write_roots: Vec<PathBuf>,
    /// The bundle's owner-machine execution grant, gated by [`OwnerExecution::for_trust`].
    pub owner_execution: OwnerExecution,
}

impl Default for FamilyShellProfile {
    fn default() -> Self {
        Self {
            network: NetworkScope::Deny,
            extra_read_roots: Vec::new(),
            extra_write_roots: Vec::new(),
            owner_execution: OwnerExecution::SANDBOXED,
        }
    }
}

pub struct ShellTools {
    workspace: PathBuf,
    spec: SandboxSpec,
    family_profile: Option<FamilyShellProfile>,
    sandbox: Arc<Sandbox>,
    jobs: Arc<JobManager>,
    redactor: Arc<SecretRedactor>,
    overflow_dir: Option<PathBuf>,
    cancel: CancelToken,
    clock: Arc<dyn Clock>,
}

impl ShellTools {
    /// `spec` is the sandbox profile commands run under; the workspace is added to its read
    /// and write scope.
    pub fn new(
        workspace: impl Into<PathBuf>,
        spec: SandboxSpec,
        sandbox: Arc<Sandbox>,
        jobs: Arc<JobManager>,
    ) -> Self {
        let workspace = workspace.into();
        let spec = spec.reads(&workspace).writes(&workspace);
        Self {
            workspace,
            spec,
            family_profile: None,
            sandbox,
            jobs,
            redactor: Arc::new(SecretRedactor::new()),
            overflow_dir: None,
            cancel: CancelToken::new(),
            clock: Arc::new(SystemClock),
        }
    }

    /// Configures an opt-in profile elevated strictly for `Trust::Family` turns; `Trust::Friend`
    /// remains on the base `locked_down` profile and `Trust::Stranger` remains denied.
    pub fn with_family_profile(mut self, profile: FamilyShellProfile) -> Self {
        self.family_profile = Some(profile);
        self
    }

    /// Attaches the daemon's [`SecretRedactor`] so stdout/stderr remain scrubbed under all
    /// trust levels, including elevated `Trust::Family` dev shells.
    pub fn with_redactor(mut self, redactor: Arc<SecretRedactor>) -> Self {
        self.redactor = redactor;
        self
    }

    /// Where oversized output is saved in full.
    pub fn with_overflow_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.overflow_dir = Some(dir.into());
        self
    }

    /// The clock a monitored job's expiry is counted from.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn jobs(&self) -> &Arc<JobManager> {
        &self.jobs
    }

    /// Returns the effective [`SandboxSpec`] for a turn at `trust`.
    /// Only `Trust::Family` receives the opted-in [`FamilyShellProfile`]; every lower trust
    /// level receives the base locked-down workspace spec.
    pub fn effective_spec(&self, trust: Trust) -> SandboxSpec {
        let mut spec = self.spec.clone();
        if trust == Trust::Family
            && let Some(profile) = &self.family_profile
        {
            spec.network = profile.network;
            for p in &profile.extra_read_roots {
                if !spec.read_paths.contains(p) {
                    spec.read_paths.push(p.clone());
                }
            }
            for p in &profile.extra_write_roots {
                if !spec.write_paths.contains(p) {
                    spec.write_paths.push(p.clone());
                }
            }
        }
        if let Some(profile) = &self.family_profile {
            // A capability the bundle grants, separate from the trust ladder: only the owner's
            // turns receive it.
            spec.owner = profile.owner_execution.for_trust(trust);
        }
        spec
    }

    /// The sentence telling the agent what this bundle's owner grant adds, if anything. Only the
    /// macOS sandbox applies the grant today, so other hosts say nothing.
    fn owner_execution_note(&self) -> Option<String> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let owner = self.family_profile.as_ref()?.owner_execution;
        let mut grants = Vec::new();
        if owner.process_list {
            grants.push("see other processes (ps, pgrep, top)");
        }
        if owner.inherit_path {
            grants.push("run tools from Homebrew and ~/.local/bin by name");
        }
        if owner.unrestricted_read {
            grants.push("read any file");
        }
        if owner.keychain {
            grants.push("use the owner's login Keychain (gh, hey)");
        }
        let list = match grants.as_slice() {
            [] => return None,
            [one] => one.to_string(),
            [first, second] => format!("{first} and {second}"),
            [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
        };
        Some(format!(
            " On this machine the owner's commands (Family trust) can also {list}; writes and network keep their scope."
        ))
    }

    fn resolve_cwd(&self, requested: &str, trust: Trust) -> Result<PathBuf, String> {
        self.resolve_cwd_with_home(requested, trust, user_home_dir().as_deref())
    }

    fn resolve_cwd_with_home(
        &self,
        requested: &str,
        trust: Trust,
        home: Option<&std::path::Path>,
    ) -> Result<PathBuf, String> {
        if requested.contains('\0') {
            return Err("path contains NUL byte".into());
        }
        let expanded = if requested.starts_with('~') {
            expand_tilde_cwd(requested, home)?
        } else {
            if let Ok(path) = contain(&self.workspace, requested) {
                return Ok(path);
            }
            PathBuf::from(requested)
        };
        if expanded.is_absolute()
            && let Ok(canon_req) = ouro_sandbox::canonical(&expanded)
        {
            if let Ok(canon_ws) = ouro_sandbox::canonical(&self.workspace)
                && canon_req.starts_with(&canon_ws)
            {
                return Ok(canon_req);
            }
            if trust == Trust::Family
                && let Some(profile) = &self.family_profile
            {
                for root in profile
                    .extra_write_roots
                    .iter()
                    .chain(profile.extra_read_roots.iter())
                {
                    if let Ok(canon_root) = ouro_sandbox::canonical(root)
                        && canon_req.starts_with(&canon_root)
                    {
                        return Ok(canon_req);
                    }
                }
            }
        }
        Err(format!("`{requested}` is outside the workspace"))
    }

    /// Runs a `shell` call. A foreground command that fails, times out or is cancelled through
    /// `cancel` is an error result that still carries every field of the structured body.
    fn run(
        &self,
        a: &Value,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<ToolOutcome, String> {
        let trust = ctx.trust;
        let monitor = crate::monitor::Request::parse(a)?;
        let command = a
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or("`command` (non-empty string) is required")?;
        let cwd = match a.get("cwd").and_then(Value::as_str) {
            Some(c) => self.resolve_cwd(c, trust)?,
            None => self.workspace.canonicalize().map_err(|e| e.to_string())?,
        };
        let mut spec = self.effective_spec(trust);
        // Keep configured workspace paths unconditionally so missing workspace errors fail loud,
        // while dropping optional extra roots that are absent on this host.
        spec.read_paths
            .retain(|p| self.spec.read_paths.contains(p) || p.exists());
        spec.write_paths
            .retain(|p| self.spec.write_paths.contains(p) || p.exists());
        if let Some(ms) = a.get("timeout_ms").and_then(Value::as_u64) {
            let cap = self.spec.limits.timeout_ms.max(MAX_SHELL_TIMEOUT_MS);
            spec = spec.timeout_ms(ms.clamp(1, cap));
        }
        if let Some(monitor) = monitor {
            let id = self
                .jobs
                .start(&spec, command, &cwd)
                .map_err(|e| e.to_string())?;
            let cwd = cwd.to_string_lossy();
            let now_ms = self.clock.now_ms();
            return match monitor.register(self.jobs.store(), ctx, now_ms, &id, command, &cwd) {
                Ok(body) => Ok(ToolOutcome::ok(body.to_string())),
                Err(e) => {
                    let _ = self.jobs.kill(&id);
                    Err(format!(
                        "the job could not be watched, so it was stopped: {e}"
                    ))
                }
            };
        }
        if a.get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let id = self
                .jobs
                .start(&spec, command, &cwd)
                .map_err(|e| e.to_string())?;
            return Ok(ToolOutcome::ok(
                json!({
                    "job_id": id,
                    "note": "running in the background; check it with job_status, stop it with job_kill, or start it with wake_on to be woken instead"
                })
                .to_string(),
            ));
        }
        let cmd = if cfg!(windows) {
            CommandSpec::new("cmd", &["/C", command], &cwd)
        } else {
            CommandSpec::new("/bin/sh", &["-c", command], &cwd)
        };
        let out = self
            .sandbox
            .run(&spec, &cmd, cancel, self.overflow_dir.as_deref())
            .map_err(|e| format!("{}: {e}", e.code()))?;
        let stdout = self.redactor.redact(&out.stdout);
        let stderr = self.redactor.redact(&out.stderr);
        let full_output_note = out
            .overflow_artifact
            .as_deref()
            .and_then(|path| self.settle_overflow(path));
        let mut body = json!({
            "exit_code": out.exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "timed_out": out.timed_out,
            "cancelled": out.cancelled,
            "output_truncated": out.stdout_truncated || out.stderr_truncated,
            "full_output": out.overflow_artifact.map(|p| p.to_string_lossy().into_owned()),
            "sandbox": out.backend,
        });
        if out.timed_out {
            body["note"] = json!(format!(
                "stopped at the {} ms time limit; raise timeout_ms (up to {MAX_SHELL_TIMEOUT_MS}) or run it with background: true",
                spec.limits.timeout_ms
            ));
        } else if out.cancelled {
            body["note"] = json!("stopped because the turn was cancelled");
        }
        if let Some(note) = full_output_note {
            body["full_output_note"] = json!(note);
        }
        Ok(ToolOutcome {
            content: body.to_string(),
            is_error: out.timed_out || out.cancelled || out.exit_code != Some(0),
            media: Vec::new(),
        })
    }

    /// Scrubs the full output the sandbox saved raw, so a secret the inline output hides is not
    /// kept on disk or shown by a later read_file range that splits it, and returns how to page
    /// it when the file tools can reach it.
    fn settle_overflow(&self, path: &Path) -> Option<String> {
        let text = std::fs::read_to_string(path).ok()?;
        let cap = self.spec.limits.max_capture_bytes;
        let clean = self.redactor.redact(&text);
        if clean != text {
            std::fs::write(path, clean.as_bytes()).ok()?;
        }
        let saved = measure_saved_output(&text, &clean, cap);
        let resolved = contain(&self.workspace, &path.to_string_lossy()).ok()?;
        let root = self.workspace.canonicalize().ok()?;
        let rel = resolved
            .strip_prefix(&root)
            .ok()?
            .to_string_lossy()
            .replace('\\', "/");
        let stderr = saved
            .stderr_from
            .map(|line| format!(" and stderr from line {line}"))
            .unwrap_or_default();
        let (all, cut) = if saved.cut_streams.is_empty() {
            ("All ", String::new())
        } else {
            (
                "",
                format!(
                    " Only the first {} of {} was kept.",
                    size(cap),
                    saved.cut_streams.join(" and ")
                ),
            )
        };
        Some(format!(
            "{all}{} lines of output are saved in `{rel}`, stdout from line 2{stderr}.{cut} Page through them with read_file (start_line -100 shows the last 100 lines) or search them with grep, path `{rel}`, rather than running the command again.",
            saved.lines
        ))
    }

    fn job_id(a: &Value) -> Result<&str, String> {
        a.get("job_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "`job_id` (string) is required".into())
    }
}

/// Measures a saved full output: its scrubbed lines, where stderr starts (the line after the
/// first stderr header, which follows stdout) and, from the raw text as the sandbox wrote it,
/// which streams filled the `cap` bytes it keeps of each.
fn measure_saved_output(raw: &str, clean: &str, cap: usize) -> SavedOutput {
    let mut saved = SavedOutput {
        lines: 0,
        stderr_from: None,
        cut_streams: Vec::new(),
    };
    for (i, line) in clean.lines().enumerate() {
        if saved.stderr_from.is_none() && i > 0 && line == STDERR_HEADER {
            saved.stderr_from = Some(i + 2);
        }
        saved.lines = i + 1;
    }
    let body = raw
        .strip_prefix(STDOUT_HEADER)
        .and_then(|rest| rest.strip_prefix('\n'))
        .unwrap_or(raw);
    let separator = format!("\n{STDERR_HEADER}\n");
    let (stdout, stderr) = body.split_once(&separator).unwrap_or((body, ""));
    let stderr = stderr.strip_suffix('\n').unwrap_or(stderr);
    for (name, stream) in [("stdout", stdout), ("stderr", stderr)] {
        if stream.len() >= cap {
            saved.cut_streams.push(name);
        }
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
        let mut shell_description = format!(
            "Run a shell command in the sandboxed workspace. In the foreground it returns exit code, stdout and stderr; output over {} per stream is cut and saved in the file `full_output` names. With background true it returns a job_id that survives restarts. With wake_on it runs in the background and wakes you when it exits or prints a matching line, spending no turn while it waits: use it instead of polling. Optional cwd and timeout_ms (at most 600000). Temp files go in $TMPDIR; /tmp is closed. Network access and writes outside the workspace are denied unless agent.json allows them.",
            size(self.spec.limits.max_capture_bytes)
        );
        if let Some(note) = self.owner_execution_note() {
            shell_description.push_str(&note);
        }
        vec![
            ToolDescriptor::new(
                "shell",
                shell_description,
                json!({
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": {"type": "string", "description": "Shell command line to run inside the sandboxed workspace."},
                        "cwd": {"type": "string", "description": "Optional working directory relative to the workspace root."},
                        "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MAX_SHELL_TIMEOUT_MS, "description": "Optional execution timeout in milliseconds (clamped up to 600000)."},
                        "background": {"type": "boolean", "description": "Set true to launch a persistent background job tracked by `ouro-arc` (default false)."},
                        "repeatable": {"type": "boolean", "description": "Set true when running it twice does no harm: it only reads, or a key or name makes a repeat a no-op. If a message arrives before it starts, it still runs and you read the message after. Leave it out for anything a \"wait, don't\" should stop."},
                        "wake_on": {"type": "string", "enum": ["exit", "line"], "description": "Run it in the background and wake you with a turn when it exits (`exit`) or a line of its output matches `match` (`line`). No turn is spent while it waits. Make the command block until the thing happens: `until ping -c1 -t2 host; do sleep 60; done`, `gh run watch 123 --interval 120`, `tail -f app.log | grep --line-buffered ERROR`. It stops the job after the first wake unless `max_wakes` says more, and wakes you once more if the job expires or crashes."},
                        "match": {"type": "string", "description": "With `wake_on: line`, the regex a line of output must match."},
                        "prompt": {"type": "string", "description": "What to do when it wakes you. The wake also carries the exit code, the matched lines and the end of the output."},
                        "max_wakes": {"type": "integer", "minimum": 1, "maximum": 100, "description": "How many times it may wake you (default 1). After the last wake the job is stopped."},
                        "debounce_seconds": {"type": "integer", "minimum": 0, "maximum": 3600, "description": "With `line`: wait this long after a match to gather the burst into one wake (default 0)."},
                        "expires_in_minutes": {"type": "integer", "minimum": 1, "maximum": 43200, "description": "Stop the job and tell you it expired after this long (default 1440, one day)."},
                        "target_sense": {"type": "string", "description": "Optional sense to report the wake in, paired with `target_conversation_id`."},
                        "target_conversation_id": {"type": "string", "description": "Optional conversation to report the wake in, paired with `target_sense`."}
                    }
                }),
            )
            .with_effect(Effect::Consequential, false)
            .with_repeatable(),
            ToolDescriptor::new(
                "job_status",
                "Show a background shell job: status (`running`, `exited`, `dead` or `killed`), exit code, PID, command and the recent log tail.",
                id.clone(),
            ),
            ToolDescriptor::new(
                "job_kill",
                "Stop a background shell job and its process group. Returns the job and its recent log tail.",
                id,
            )
            .with_effect(Effect::Write, false),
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
                if ctx.trust < Trust::Friend {
                    Err(format!(
                        "`shell` requires Friend or Family trust; effective trust is {:?}",
                        ctx.trust
                    ))
                } else {
                    self.run(&call.input, ctx, cancel)
                }
            }
            "job_status" => Self::job_id(&call.input).and_then(|id| {
                let job = self.jobs.status(id).map_err(|e| e.to_string())?;
                Ok(ToolOutcome::ok(
                    self.redactor
                        .redact(&self.jobs.describe(&job, 8000).to_string()),
                ))
            }),
            "job_kill" => {
                if ctx.trust < Trust::Friend {
                    Err(format!(
                        "`job_kill` requires Friend or Family trust; effective trust is {:?}",
                        ctx.trust
                    ))
                } else {
                    Self::job_id(&call.input).and_then(|id| {
                        let job = self.jobs.kill(id).map_err(|e| e.to_string())?;
                        Ok(ToolOutcome::ok(
                            self.redactor
                                .redact(&self.jobs.describe(&job, 2000).to_string()),
                        ))
                    })
                }
            }
            other => Err(format!("unknown tool `{other}`")),
        };
        result.unwrap_or_else(ToolOutcome::error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_arc::ArcStore;

    fn make_shell(
        work: &std::path::Path,
        state: &std::path::Path,
        profile: Option<FamilyShellProfile>,
        redactor: Arc<SecretRedactor>,
    ) -> ShellTools {
        let store = Arc::new(ArcStore::open(&state.join("state/ouro.db")).unwrap());
        let sandbox = Arc::new(Sandbox::detect());
        let jobs = Arc::new(JobManager::new(
            store,
            Arc::clone(&sandbox),
            state.join("jobs"),
        ));
        let mut shell = ShellTools::new(work, SandboxSpec::locked_down("workspace"), sandbox, jobs)
            .with_redactor(redactor);
        if let Some(p) = profile {
            shell = shell.with_family_profile(p);
        }
        shell
    }

    #[test]
    fn default_shell_remains_locked_down_for_friend_and_family() {
        let work = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let shell = make_shell(
            work.path(),
            state.path(),
            None,
            Arc::new(SecretRedactor::new()),
        );

        for trust in [Trust::Friend, Trust::Family] {
            let spec = shell.effective_spec(trust);
            assert_eq!(spec.network, NetworkScope::Deny, "trust={trust:?}");
            assert_eq!(spec.read_paths, vec![work.path().to_path_buf()]);
            assert_eq!(spec.write_paths, vec![work.path().to_path_buf()]);
        }
    }

    #[test]
    fn family_profile_elevates_only_family_and_keeps_friend_locked_down_and_stranger_denied() {
        let work = tempfile::tempdir().unwrap();
        let extra_read = tempfile::tempdir().unwrap();
        let extra_write = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let profile = FamilyShellProfile {
            network: NetworkScope::Unrestricted,
            extra_read_roots: vec![extra_read.path().to_path_buf()],
            extra_write_roots: vec![extra_write.path().to_path_buf()],
            owner_execution: OwnerExecution::SANDBOXED,
        };
        let shell = make_shell(
            work.path(),
            state.path(),
            Some(profile),
            Arc::new(SecretRedactor::new()),
        );

        // Friend never receives familyNetwork or extra roots.
        let friend_spec = shell.effective_spec(Trust::Friend);
        assert_eq!(friend_spec.network, NetworkScope::Deny);
        assert_eq!(friend_spec.read_paths, vec![work.path().to_path_buf()]);
        assert_eq!(friend_spec.write_paths, vec![work.path().to_path_buf()]);

        // Family receives the opted-in NetworkScope and extra read/write roots.
        let family_spec = shell.effective_spec(Trust::Family);
        assert_eq!(family_spec.network, NetworkScope::Unrestricted);
        assert!(
            family_spec
                .read_paths
                .contains(&extra_read.path().to_path_buf())
        );
        assert!(
            family_spec
                .write_paths
                .contains(&extra_write.path().to_path_buf())
        );

        // Seatbelt profile for Family still denies /dev/tty ioctl (TIOCSTI protection).
        let resolved = ouro_sandbox::resolve_paths(&family_spec).unwrap();
        let sbpl = ouro_sandbox::seatbelt_profile(
            &resolved,
            &ouro_sandbox::system_read_paths(),
            family_spec.network,
        );
        assert!(sbpl.contains("(deny file-ioctl (literal \"/dev/tty\"))"));
        assert!(sbpl.contains("(allow network*)"));

        // Stranger and Acquaintance are refused outright.
        for low in [Trust::Stranger, Trust::Acquaintance] {
            let out = shell.execute(
                &ToolCall {
                    id: "c1".into(),
                    name: "shell".into(),
                    input: json!({"command": "echo hi"}),
                },
                &ToolContext {
                    bundle_id: "b".into(),
                    session_id: "s".into(),
                    trust: low,
                    approved: false,
                    subagent_depth: 0,
                    action_key: None,
                },
            );
            assert!(out.is_error, "{low:?}");
            assert!(out.content.contains("Friend or Family"), "{}", out.content);
        }

        // cwd inside extra_write is permitted ONLY for Trust::Family, never Trust::Friend.
        let extra_cwd = extra_write.path().to_string_lossy().into_owned();
        assert!(shell.resolve_cwd(&extra_cwd, Trust::Family).is_ok());
        assert!(shell.resolve_cwd(&extra_cwd, Trust::Friend).is_err());

        // Symlinked root alias (like macOS `/var` -> `/private/var`) resolves cleanly for Family
        // while symlinks escaping outside the allowed root are still refused.
        #[cfg(unix)]
        {
            let alias_dir = tempfile::tempdir().unwrap();
            let symlinked_root = alias_dir.path().join("var-alias");
            std::os::unix::fs::symlink(extra_write.path(), &symlinked_root).unwrap();
            let sub = extra_write.path().join("repo");
            std::fs::create_dir(&sub).unwrap();
            let aliased_sub = symlinked_root.join("repo").to_string_lossy().into_owned();
            assert!(shell.resolve_cwd(&aliased_sub, Trust::Family).is_ok());
            assert!(shell.resolve_cwd(&aliased_sub, Trust::Friend).is_err());

            let outside = tempfile::tempdir().unwrap();
            let escape_link = extra_write.path().join("escape");
            std::os::unix::fs::symlink(outside.path(), &escape_link).unwrap();
            let escaped = escape_link.to_string_lossy().into_owned();
            assert!(shell.resolve_cwd(&escaped, Trust::Family).is_err());
        }
    }

    #[test]
    fn family_loopback_profile_applies_only_to_family() {
        let work = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let profile = FamilyShellProfile {
            network: NetworkScope::Loopback,
            extra_read_roots: Vec::new(),
            extra_write_roots: Vec::new(),
            owner_execution: OwnerExecution::SANDBOXED,
        };
        let shell = make_shell(
            work.path(),
            state.path(),
            Some(profile),
            Arc::new(SecretRedactor::new()),
        );
        assert_eq!(
            shell.effective_spec(Trust::Family).network,
            NetworkScope::Loopback
        );
        assert_eq!(
            shell.effective_spec(Trust::Friend).network,
            NetworkScope::Deny
        );
    }

    #[test]
    fn saved_output_is_measured_and_capped_streams_are_named() {
        let raw = "--- stdout ---\none\ntwo\n--- stderr ---\noops\n";
        let saved = measure_saved_output(raw, raw, 100);
        assert_eq!(saved.lines, 5);
        assert_eq!(saved.stderr_from, Some(5));
        assert!(saved.cut_streams.is_empty());
        let capped = measure_saved_output(raw, raw, 4);
        assert_eq!(capped.cut_streams, vec!["stdout", "stderr"]);
        let quiet = "--- stdout ---\n\n--- stderr ---\n\n";
        assert_eq!(measure_saved_output(quiet, quiet, 100).stderr_from, Some(4));
        assert_eq!(size(4 << 20), "4 MiB");
        assert_eq!(size(64 << 10), "64 KiB");
        assert_eq!(size(100), "100 bytes");
    }

    #[test]
    fn resolve_cwd_expands_tilde_and_stays_fail_closed() {
        let fake_home = tempfile::tempdir().unwrap();
        let work = fake_home.path().join("AgentBundles/ouro.ouro");
        let work_sub = work.join("sub");
        let extra_read = fake_home.path().join("docs");
        let extra_write = fake_home.path().join("code");
        let extra_repo = extra_write.join("ouroboros");
        let outside = fake_home.path().join("private");
        for d in [&work_sub, &extra_read, &extra_repo, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let state = tempfile::tempdir().unwrap();
        let profile = FamilyShellProfile {
            network: NetworkScope::Deny,
            extra_read_roots: vec![extra_read.clone()],
            extra_write_roots: vec![extra_write.clone()],
            owner_execution: OwnerExecution::SANDBOXED,
        };
        let shell = make_shell(
            &work,
            state.path(),
            Some(profile),
            Arc::new(SecretRedactor::new()),
        );
        let home = Some(fake_home.path());

        // `~/...` inside workspace succeeds for both Friend and Family.
        let resolved_ws = shell
            .resolve_cwd_with_home("~/AgentBundles/ouro.ouro/sub", Trust::Friend, home)
            .unwrap();
        assert_eq!(resolved_ws, ouro_sandbox::canonical(&work_sub).unwrap());

        // `~/...` inside extra_write_roots and extra_read_roots succeeds ONLY for Family.
        let resolved_write = shell
            .resolve_cwd_with_home("~/code/ouroboros", Trust::Family, home)
            .unwrap();
        assert_eq!(
            resolved_write,
            ouro_sandbox::canonical(&extra_repo).unwrap()
        );
        assert!(
            shell
                .resolve_cwd_with_home("~/code/ouroboros", Trust::Friend, home)
                .is_err()
        );

        let resolved_read = shell
            .resolve_cwd_with_home("~/docs", Trust::Family, home)
            .unwrap();
        assert_eq!(resolved_read, ouro_sandbox::canonical(&extra_read).unwrap());
        assert!(
            shell
                .resolve_cwd_with_home("~/docs", Trust::Friend, home)
                .is_err()
        );

        // Bare `~` outside allowed roots is rejected; allowed when home itself is an allowed root.
        assert!(
            shell
                .resolve_cwd_with_home("~", Trust::Family, home)
                .is_err()
        );
        let home_allowed_shell = make_shell(
            &work,
            state.path(),
            Some(FamilyShellProfile {
                network: NetworkScope::Deny,
                extra_read_roots: vec![fake_home.path().to_path_buf()],
                extra_write_roots: Vec::new(),
                owner_execution: OwnerExecution::SANDBOXED,
            }),
            Arc::new(SecretRedactor::new()),
        );
        assert_eq!(
            home_allowed_shell
                .resolve_cwd_with_home("~", Trust::Family, home)
                .unwrap(),
            ouro_sandbox::canonical(fake_home.path()).unwrap()
        );

        // Outside paths, parent traversal, `~otheruser`, and missing HOME all fail closed.
        assert!(
            shell
                .resolve_cwd_with_home("~/private", Trust::Family, home)
                .is_err()
        );
        assert!(
            shell
                .resolve_cwd_with_home("~/code/../private", Trust::Family, home)
                .is_err()
        );
        let other_err = shell
            .resolve_cwd_with_home("~otheruser/code", Trust::Family, home)
            .unwrap_err();
        assert!(other_err.contains("unsupported `~user`"), "{other_err}");
        assert!(
            shell
                .resolve_cwd_with_home("~/code", Trust::Family, None)
                .is_err()
        );

        // Symlink inside an allowed root escaping outside fails closed even via `~/...`.
        #[cfg(unix)]
        {
            let escape_link = extra_write.join("escape");
            std::os::unix::fs::symlink(&outside, &escape_link).unwrap();
            assert!(
                shell
                    .resolve_cwd_with_home("~/code/escape", Trust::Family, home)
                    .is_err()
            );
        }
    }
}
