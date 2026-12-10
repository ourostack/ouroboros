//! The built-in shell: `shell` (foreground or `background: true`), `job_status`, `job_kill`.
//! Every command runs through `ouro-sandbox`; when the host cannot enforce the profile the tool
//! returns the typed refusal and runs nothing.

use crate::fs::contain;
use crate::jobs::JobManager;
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_sandbox::{CommandSpec, NetworkScope, Sandbox, SandboxSpec};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

const MAX_SHELL_TIMEOUT_MS: u64 = 600_000;

/// Opt-in shell elevation applied ONLY when `ctx.trust == Trust::Family`.
/// Defaults to fail-closed (`NetworkScope::Deny`, no extra filesystem roots).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilyShellProfile {
    pub network: NetworkScope,
    pub extra_read_roots: Vec<PathBuf>,
    pub extra_write_roots: Vec<PathBuf>,
}

impl Default for FamilyShellProfile {
    fn default() -> Self {
        Self {
            network: NetworkScope::Deny,
            extra_read_roots: Vec::new(),
            extra_write_roots: Vec::new(),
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
        spec
    }

    fn resolve_cwd(&self, requested: &str, trust: Trust) -> Result<PathBuf, String> {
        if requested.contains('\0') {
            return Err("path contains NUL byte".into());
        }
        if let Ok(path) = contain(&self.workspace, requested) {
            return Ok(path);
        }
        let req_path = std::path::Path::new(requested);
        if req_path.is_absolute()
            && let Ok(canon_req) = ouro_sandbox::canonical(req_path)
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

    fn run(&self, a: &Value, trust: Trust) -> Result<String, String> {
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
        let stdout = self.redactor.redact(&out.stdout);
        let stderr = self.redactor.redact(&out.stderr);
        Ok(json!({
            "exit_code": out.exit_code,
            "stdout": stdout,
            "stderr": stderr,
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
                "Execute a shell command inside the sandboxed workspace (foreground with exit code, stdout, stderr, and overflow artifact path, or background with a persistent job_id that survives restarts). Accepts command plus optional workspace-relative cwd, timeout_ms (up to 600000), and background boolean; network access and writes outside the workspace remain denied by default unless explicitly opted in for Family trust via agent.json. Consequential tool requiring Friend or Family trust; refuses without executing when the host sandbox cannot enforce the profile. Do not use shell for tasks covered by read_file, edit_file, apply_patch, glob, grep, fetch_url, arc_query, sense_status, or MCP tools.",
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
                    self.run(&call.input, ctx.trust)
                }
            }
            "job_status" => Self::job_id(&call.input).and_then(|id| {
                let job = self.jobs.status(id).map_err(|e| e.to_string())?;
                Ok(self
                    .redactor
                    .redact(&self.jobs.describe(&job, 8000).to_string()))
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
                        Ok(self
                            .redactor
                            .redact(&self.jobs.describe(&job, 2000).to_string()))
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
}
