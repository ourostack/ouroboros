//! The built-in shell: `shell` (foreground or `background: true`), `job_status`, `job_kill`.
//! Every command runs through `ouro-sandbox`; when the host cannot enforce the profile the tool
//! returns the typed refusal and runs nothing.

use crate::fs::contain;
use crate::jobs::JobManager;
use ouro_core::{
    CancelToken, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_sandbox::{CommandSpec, Sandbox, SandboxSpec};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

const MAX_SHELL_TIMEOUT_MS: u64 = 600_000;

pub struct ShellTools {
    workspace: PathBuf,
    spec: SandboxSpec,
    sandbox: Arc<Sandbox>,
    jobs: Arc<JobManager>,
    overflow_dir: Option<PathBuf>,
    cancel: CancelToken,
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
            sandbox,
            jobs,
            overflow_dir: None,
            cancel: CancelToken::new(),
        }
    }

    /// Where oversized output is saved in full.
    pub fn with_overflow_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.overflow_dir = Some(dir.into());
        self
    }

    pub fn jobs(&self) -> &Arc<JobManager> {
        &self.jobs
    }

    fn run(&self, a: &Value) -> Result<String, String> {
        let command = a
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or("`command` (non-empty string) is required")?;
        let cwd = match a.get("cwd").and_then(Value::as_str) {
            Some(c) => contain(&self.workspace, c)?,
            None => self.workspace.canonicalize().map_err(|e| e.to_string())?,
        };
        let mut spec = self.spec.clone();
        if let Some(ms) = a.get("timeout_ms").and_then(Value::as_u64) {
            let cap = self.spec.limits.timeout_ms.max(MAX_SHELL_TIMEOUT_MS);
            spec = spec.timeout_ms(ms.clamp(1, cap));
        }
        if a.get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let id = self
                .jobs
                .start(&spec, command, &cwd)
                .map_err(|e| e.to_string())?;
            return Ok(json!({
                "job_id": id,
                "note": "running in the background; poll with job_status, stop with job_kill"
            })
            .to_string());
        }
        let cmd = if cfg!(windows) {
            CommandSpec::new("cmd", &["/C", command], &cwd)
        } else {
            CommandSpec::new("/bin/sh", &["-c", command], &cwd)
        };
        let out = self
            .sandbox
            .run(&spec, &cmd, &self.cancel, self.overflow_dir.as_deref())
            .map_err(|e| format!("{}: {e}", e.code()))?;
        Ok(json!({
            "exit_code": out.exit_code,
            "stdout": out.stdout,
            "stderr": out.stderr,
            "timed_out": out.timed_out,
            "output_truncated": out.stdout_truncated || out.stderr_truncated,
            "full_output": out.overflow_artifact.map(|p| p.to_string_lossy().into_owned()),
            "sandbox": out.backend,
        })
        .to_string())
    }

    fn job_id(a: &Value) -> Result<&str, String> {
        a.get("job_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "`job_id` (string) is required".into())
    }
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
        vec![
            ToolDescriptor::new(
                "shell",
                "Execute a shell command inside the sandboxed workspace (foreground with exit code, stdout, stderr, and overflow artifact path, or background with a persistent job_id that survives restarts). Accepts command plus optional workspace-relative cwd, timeout_ms (up to 600000), and background boolean; network access is denied by the sandbox and writes outside the workspace are blocked. Consequential tool requiring Friend or Family trust; refuses without executing when the host sandbox cannot enforce the profile. Do not use shell for tasks covered by read_file, edit_file, glob, grep, fetch_url, arc_query, sense_status, or MCP tools.",
                json!({
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": {"type": "string", "description": "Shell command line to run inside the sandboxed workspace."},
                        "cwd": {"type": "string", "description": "Optional working directory relative to the workspace root."},
                        "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MAX_SHELL_TIMEOUT_MS, "description": "Optional execution timeout in milliseconds (clamped up to 600000)."},
                        "background": {"type": "boolean", "description": "Set true to launch a persistent background job tracked by `ouro-arc` (default false)."}
                    }
                }),
            )
            .with_effect(Effect::Consequential, false),
            ToolDescriptor::new(
                "job_status",
                "Inspect a background shell job started with `shell` (`background: true`), returning its current status (`running`, `exited`, `dead`, or `killed`), exit code, PID, command, and recent log tail. Accepts a required job_id string and reads durable job state from `ouro-arc`. Read-only with no side effects. Use this to poll long-running background commands instead of running `ps` or reading raw log files through shell.",
                id.clone(),
            ),
            ToolDescriptor::new(
                "job_kill",
                "Terminate a running background shell job and its entire process group, updating its durable status to `killed` in `ouro-arc`. Accepts a required job_id string and returns the final job descriptor and recent log tail. Terminates local processes and requires Friend or Family trust. Only call this to stop a job started by `shell` (`background: true`), not to inspect running jobs (use job_status instead).",
                id,
            )
            .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let result = match call.name.as_str() {
            "shell" => {
                if ctx.trust < Trust::Friend {
                    Err(format!(
                        "`shell` requires Friend or Family trust; effective trust is {:?}",
                        ctx.trust
                    ))
                } else {
                    self.run(&call.input)
                }
            }
            "job_status" => Self::job_id(&call.input).and_then(|id| {
                let job = self.jobs.status(id).map_err(|e| e.to_string())?;
                Ok(self.jobs.describe(&job, 8000).to_string())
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
                        Ok(self.jobs.describe(&job, 2000).to_string())
                    })
                }
            }
            other => Err(format!("unknown tool `{other}`")),
        };
        match result {
            Ok(text) => ToolOutcome::ok(text),
            Err(e) => ToolOutcome::error(e),
        }
    }
}
