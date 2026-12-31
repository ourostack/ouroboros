//! The built-in shell: `shell` (foreground or `background: true`), `job_status`, `job_kill`.
//! Family turns act as the owner, so their commands run as the owner's own terminal runs them.
//! Everyone else's run in `ouro-sandbox`; when the host cannot enforce the profile the tool returns
//! the typed refusal and runs nothing.

use crate::alarms::Names;
use crate::fs::{Access, Place, contain, reach};
use crate::jobs::{JobError, JobManager, mode};
use ouro_arc::JobRecord;
use ouro_core::exec::MAX_SHELL_TIMEOUT_MS;
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, Effect, SystemClock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust,
};
use ouro_sandbox::{GUEST_PROGRAMS, Sandbox, SandboxSpec};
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

/// What a sandboxed turn is told when its command fails. A refusal reads differently in every program
/// (or not at all), so this states the limits instead of guessing from the output.
fn if_blocked(guest: bool, editors: bool) -> Value {
    let mut told = json!({
        "by": "the shell sandbox",
        "why": "only Family turns (the owner and their family) run outside it; this one reads system files and the workspace (in a guest's turn, of the agent's bundle only `skills` and the files sent in that chat), writes what in the workspace isn't the owner's (such as `habits`, `hooks.json` and `friends`), can't remove or rename a folder it was given, only change what is in it, and has no network or keychain; a guest's makes no symbolic links or named pipes",
        "fix": "write to $TMPDIR (in the agent's bundle, a guest's only place to write) or a workspace folder that isn't the owner's, without the network; use `schedule_task` for work that repeats; or have the owner ask in their own chat",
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

pub struct ShellTools {
    place: Place,
    spec: SandboxSpec,
    sandbox: Arc<Sandbox>,
    jobs: Arc<JobManager>,
    redactor: Arc<SecretRedactor>,
    overflow_dir: Option<PathBuf>,
    cancel: CancelToken,
    clock: Arc<dyn Clock>,
    is_card: Arc<dyn Fn(&str) -> bool + Send + Sync>,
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
            cancel: CancelToken::new(),
            clock: Arc::new(SystemClock),
            is_card: Arc::new(|_| false),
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
                // A guest's jobs carry their chat's name, which is its temp folder's.
                let chat = temp.file_name().unwrap_or_default();
                spec.profile = chat.to_string_lossy().into();
            }
            spec.read_paths.extend(self.place.readable(ctx));
            spec.write_paths.extend(self.place.writable(ctx.trust));
            spec
        }
    }

    /// Runs a `shell` call. A foreground command that fails, times out or is cancelled through
    /// `cancel` is an error result that still carries every field of the structured body.
    fn run(
        &self,
        a: &Value,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<ToolOutcome, String> {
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
        if let Some(ms) = a.get("timeout_ms").and_then(Value::as_u64) {
            let cap = self.spec.limits.timeout_ms.max(MAX_SHELL_TIMEOUT_MS);
            spec = spec.timeout_ms(ms.clamp(1, cap));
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
                },
                now_ms,
                &id,
                command,
                &cwd,
            ) {
                Ok(mut body) => {
                    body["sandbox"] = json!(self.sandbox_now(&id));
                    Ok(ToolOutcome::ok(body.to_string()))
                }
                Err(e) => Err(watch_failure(&id, &e, self.jobs.kill_if_running(&id))),
            };
        }
        if a.get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let id = self
                .jobs
                .start(&spec, command, &cwd, ctx)
                .map_err(|e| e.to_string())?;
            return Ok(ToolOutcome::ok(
                json!({
                    "job_id": id,
                    "sandbox": self.sandbox_now(&id),
                    "note": "running in the background; check it with job_status, stop it with job_kill, or start it with wake_on to be woken instead"
                })
                .to_string(),
            ));
        }
        let limit = Some(spec.limits.timeout_ms);
        let cmd = self
            .jobs
            .shell_command(ctx, limit, command, &cwd, None)
            .map_err(|e| e.to_string())?;
        // A guest can't open what is saved for the agent, so none of theirs is.
        let saved = self.overflow_dir.as_deref();
        let saved = saved.filter(|_| !ctx.trust.is_guest());
        let out = self
            .sandbox
            .run(&spec, &cmd, cancel, saved)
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
            "sandbox": mode(&out.backend),
        });
        if !spec.unsandboxed && out.exit_code != Some(0) {
            body["if_blocked"] = if_blocked(spec.guest, self.place.is_editors());
        }
        if out.timed_out {
            body["note"] = json!(format!(
                "stopped at the {} ms time limit; raise timeout_ms (up to {MAX_SHELL_TIMEOUT_MS}) or run it with background: true",
                spec.limits.timeout_ms
            ));
        } else if out.cancelled {
            body["note"] = json!("stopped because the turn was cancelled");
        } else if let Some(note) = ended_note(&out.ended) {
            body["note"] = json!(self.redactor.redact(&note));
        }
        if ctx.trust.is_guest() && body["output_truncated"] == true {
            body["full_output_note"] = json!(
                "the rest wasn't kept; send long output to a file in $TMPDIR and read it in parts"
            );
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
        let resolved = contain(&self.place.root, &path.to_string_lossy()).ok()?;
        let root = self.place.root.canonicalize().ok()?;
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
        if job.exit_code.is_some_and(|code| code != 0) && !job.sandbox_profile.starts_with("none:")
        {
            body["if_blocked"] = if_blocked(guest, self.place.is_editors());
        }
        ToolOutcome::ok(self.redactor.redact(&body.to_string()))
    }

    /// The job a call names. A guest's turn finds only those its own chat started.
    fn job(&self, a: &Value, ctx: &ToolContext) -> Result<JobRecord, String> {
        let id = a.get("job_id").and_then(Value::as_str);
        let id = id.ok_or("`job_id` (string) is required")?;
        let job = self.jobs.status(id).map_err(|e| e.to_string())?;
        let chat = self.effective_spec(ctx).profile;
        if ctx.trust.is_guest() && job.sandbox_profile.split(':').nth(1) != Some(&chat) {
            return Err(JobError::Unknown(id.into()).to_string());
        }
        Ok(job)
    }
}

/// Says which processes the end of a foreground call ended, or `None` when it left none running.
fn ended_note(ended: &[(u32, String)]) -> Option<String> {
    // 10: Copilot 2026-12-29, enough to recognise what was started, while a command that left
    // hundreds can't fill the result; a guess, not measured.
    const MAX_NAMED: usize = 10;
    let mut named: Vec<String> = ended
        .iter()
        .take(MAX_NAMED)
        .map(|(pid, name)| format!("{name} (pid {pid})"))
        .collect();
    if ended.len() > MAX_NAMED {
        named.push(format!("{} more", ended.len() - MAX_NAMED));
    }
    (!named.is_empty()).then(|| {
        format!(
            "the command finished and left processes running, which were stopped with it: {}. To keep something running after the call, run it with background: true",
            named.join(", ")
        )
    })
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
        let in_shell = if cfg!(windows) {
            " in cmd"
        } else if Path::new("/bin/bash").exists() {
            " in bash"
        } else {
            " in sh"
        };
        let shell_description = format!(
            "Run a shell command{}. Unsandboxed in a Family turn (owner and family); else a sandbox keeps it to the workspace (read-only in editor sessions) and $TMPDIR, with no network. For guests it reads only `skills` and their chat's files in the bundle and, on a Mac, only everyday commands (no Python or Git). `sandbox` in the result says which. Output past {} per stream is in `full_output`'s file, except for guests. background true returns a job_id valid after a daemon restart. wake_on runs it there and wakes you on exit or a match: filter there, not in turns. timeout_ms is at most 600000.",
            in_shell,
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
                        "command": {"type": "string", "description": "Shell command line to run. Before a change that could cut you off (a setting, a restart, the network), `ouro-v2 undo-later \"<command that puts it back>\" --what \"<the change>\"` has it undone in 5 minutes unless you confirm it with the `keep` command it prints."},
                        "cwd": {"type": "string", "description": "Optional working directory: workspace-relative, `~/...` or absolute. The workspace when left out."},
                        "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MAX_SHELL_TIMEOUT_MS, "description": "Optional execution timeout in milliseconds (clamped up to 600000)."},
                        "background": {"type": "boolean", "description": "Set true to launch a persistent background job tracked by `ouro-arc` (default false)."},
                        "repeatable": {"type": "boolean", "description": "Set true when running it twice does no harm: it only reads, or a key or name makes a repeat a no-op. If a message arrives before it starts, it still runs and you read the message after. Leave it out for anything a \"wait, don't\" should stop."},
                        "wake_on": {"type": "string", "enum": ["exit", "line"], "description": "Run it in the background and wake you when it exits (`exit`) or a line of its output matches `match` (`line`): inside this turn if it is still running, otherwise (or for a target chat) with a new turn. Waiting costs no turn. To wait for one thing, block until it happens: `until ping -c1 -t2 host; do sleep 60; done`, `gh run watch 123 --interval 120`, `tail -f app.log | grep --line-buffered ERROR`. To keep watch, run a script that does the mechanical work itself, remembers in a file what it last saw, and prints a line only when something changed and needs your decision; one that prints its status on every pass costs a turn every pass. The command can be started again from the top: when its process is lost, as in a reboot, or when you restart the watch or pause and resume it. So keep what it last saw in a file, never only in a shell variable, and make it safe to run twice. Lines it prints again wake you again, marked as maybe old news. To follow a flight, run `ouro-v2 flight XY123 2027-03-04`: it gives the call that watches it. It stops the job after the first wake unless `max_wakes` says more, and wakes you once more if the job expires, crashes or, with `line`, exits without a match, even with code 0."},
                        "match": {"type": "string", "description": "With `wake_on: line`, the regex a line of output must match."},
                        "prompt": {"type": "string", "description": "What to do when it wakes you, including when a `line` job ends without a match. The wake also carries the exit code, the matched lines and the end of the output. This text stays as you write it now, so name a card (`track/slug`) instead of copying its state or asks."},
                        "max_wakes": {"type": "integer", "minimum": 1, "description": "How many times it may wake you (default 1), not counting a wake that has nothing but maybe old news. After the last wake the job is stopped."},
                        "debounce_seconds": {"type": "integer", "minimum": 0, "description": "With `line`: wait this long after a match to gather the burst into one wake (default 0)."},
                        "expires_in_minutes": {"type": "integer", "minimum": 1, "description": "Stop the job and tell you it expired after this long (default 1440, one day)."},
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
            .with_effect(Effect::Write, false)
            .in_chat(),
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
                allowed.and_then(|()| self.run(&call.input, ctx, cancel))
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
    fn a_crowd_of_ended_processes_is_named_in_part_and_counted() {
        let ended: Vec<_> = (1..=12).map(|pid| (pid, "sleep".to_string())).collect();
        let note = ended_note(&ended).unwrap();
        assert!(note.contains("sleep (pid 10), 2 more. To keep"), "{note}");
        assert!(!note.contains("pid 11"), "{note}");
        assert_eq!(ended_note(&[]), None);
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
}
