//! `ouro-sandbox`: every shell command and local subprocess runs through here (RFC 0001 section
//! 4.7), confined unless its spec says it is the owner's own.
//!
//! * [`SandboxSpec`] declares a profile: filesystem allowlists, a [`NetworkScope`], limits and
//!   whether a verified container may stand in.
//! * [`Sandbox::detect`] probes what this host can really enforce (Seatbelt on macOS,
//!   Landlock plus seccomp on Linux, Windows), running canary processes that must see reads,
//!   writes and connections outside the profile fail. [`Capabilities::to_json`] is the
//!   `ouro doctor` view.
//! * [`Sandbox::run`] and [`Sandbox::spawn_detached`] refuse with a typed
//!   [`SandboxError::Unavailable`] naming the missing guarantee when the profile cannot be
//!   enforced. A container is used only when the profile allows it and its own canary passed.
//!   There is no silent downgrade to partial or no isolation.
//! * [`SandboxSpec::unsandboxed`] is the owner's own commands: they run as their terminal would
//!   run them, and the result's backend is [`BackendKind::Unsandboxed`].

mod apart;
#[cfg(windows)]
mod appcontainer;
mod canary;
mod container;
mod exec;
mod landlock;
mod paths;
#[cfg(test)]
#[cfg(unix)]
#[path = "../../../test-support/patience.rs"]
mod patience;
#[cfg(unix)]
mod peer;
mod priority;
mod probe;
mod procinfo;
mod seatbelt;
mod seccomp;
mod spec;
mod stop;
mod timeout;
mod windows;
#[cfg(windows)]
mod winfile;
#[cfg(windows)]
mod winjob;
#[cfg(windows)]
mod winlaunch;

#[cfg(windows)]
pub use appcontainer::{
    WindowsShellStatus, install_windows_shell, uninstall_windows_shell, windows_shell_status,
};
#[cfg(windows)]
pub use winjob::{ForegroundExits, observe_foreground_exit};

use ouro_core::CancelToken;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

pub use apart::{Apart, Asked, Ended, Stands};
pub use container::{RealContainerProbe, args as container_args, container_path};
/// Runs a command that a stop of this process ends, with all it started ([`stop_foreground`]).
pub use exec::run as run_foreground;
pub use exec::{
    ContainerHandle, Detached, Launch, RunOutput, container_running, exit_code, kill_tree,
    remove_container, try_kill_tree,
};
pub use landlock::{
    MAX_KNOWN_ABI, RulesetPlan, file_only, handled_fs, plan as landlock_plan, read_rights,
    write_rights,
};
pub use paths::{
    ResolvedPaths, canonical, open_plain, protected_folders, resolve as resolve_paths,
    system_read_paths,
};
#[cfg(unix)]
pub use peer::peer_uid;
pub use priority::{alike, run_ahead, runs_ahead};
pub use probe::{
    CanaryResult, Capabilities, ContainerObservation, ContainerProbe, HostOs, LandlockProbe,
    SeatbeltProbe, Selection, WindowsProbe, container_report, landlock_report, seatbelt_report,
    windows_report,
};
pub use procinfo::{
    ProcInfo, boot_session_id, booted_at, holds_lock, inspect as inspect_process, inspect_exactly,
    is_alive, job_argument_matches, kill_group, parse_linux_stat, parse_ps,
};
pub use seatbelt::{GUEST_PROGRAMS, profile as seatbelt_profile};
pub use seccomp::{
    FilterSpec, Insn, build as build_seccomp_filter, evaluate as evaluate_seccomp_filter,
};
pub use spec::*;
pub use stop::{
    LeftBehind, note_foreground, stop_foreground, stop_if_told, stop_left_behind, stop_self,
    told_by_hand, told_to_stop, watch_for_stop,
};
#[cfg(windows)]
pub use winfile::{
    WindowsFile, WindowsProcess, WindowsProcessIdentity, inspect_job_process,
    remove_windows_socket, windows_file, windows_process,
};

#[cfg(target_os = "linux")]
pub use landlock::abi_version as landlock_abi_version;

struct RealSeatbeltProbe;

impl SeatbeltProbe for RealSeatbeltProbe {
    fn sandbox_exec_present(&self) -> bool {
        Path::new(seatbelt::SANDBOX_EXEC).exists()
    }

    fn canary(&self) -> CanaryResult {
        canary::run_canary(&|s, c| seatbelt::prepare(s, c), true)
    }
}

fn native_report() -> Option<BackendReport> {
    match HostOs::current() {
        HostOs::Macos => Some(seatbelt_report(&RealSeatbeltProbe)),
        #[cfg(target_os = "linux")]
        HostOs::Linux => Some(landlock_report(&landlock::RealLandlockProbe)),
        HostOs::Windows => Some(windows_report(&windows::RealWindowsProbe(false))),
        _ => None,
    }
}

/// The result of probing this host's native backend, computed once per process.
fn native_cached() -> &'static Option<BackendReport> {
    static NATIVE: OnceLock<Option<BackendReport>> = OnceLock::new();
    NATIVE.get_or_init(native_report)
}

/// The variables that send a child's temp files to `dir`. macOS programs such as `mktemp` and
/// `xcrun` ask the system for the per-user temp folder before they read `TMPDIR`; the suffix
/// climbs from that folder to the root, then down to `dir`. zsh reads only `TMPPREFIX`.
fn temp_env(dir: &Path, macos: bool) -> Vec<(String, String)> {
    let dir = dir.to_string_lossy();
    let mut env: Vec<_> = ["TMPDIR", "TMP", "TEMP"]
        .map(|key| (key.to_string(), dir.to_string()))
        .into();
    env.push(("TMPPREFIX".into(), format!("{dir}/zsh")));
    if macos {
        let suffix = format!("{}{dir}", "../".repeat(16));
        env.push(("DIRHELPER_USER_DIR_SUFFIX".into(), suffix));
    }
    env
}

fn prepare_temp_dir(dir: &Path) -> Result<PathBuf, SandboxError> {
    if let Some(there) = dir.ancestors().find(|p| p.symlink_metadata().is_ok()) {
        paths::still_real(there)?;
    }
    std::fs::create_dir_all(dir)
        .map_err(|e| SandboxError::InvalidSpec(format!("temp folder {}: {e}", dir.display())))?;
    canonical(dir)
}

pub struct Sandbox {
    caps: Capabilities,
    #[cfg(windows)]
    bundle: Option<windows::Root>,
}

impl Sandbox {
    /// Probes this host's native backend (cached per process).
    pub fn detect() -> Self {
        Self::with_capabilities(Capabilities {
            os: HostOs::current(),
            native: native_cached().clone(),
            containers: Vec::new(),
        })
    }

    pub fn with_capabilities(caps: Capabilities) -> Self {
        Self {
            caps,
            #[cfg(windows)]
            bundle: None,
        }
    }

    /// Windows confinement belongs to one copy, never to the process-wide host probe.
    pub fn for_bundle(_root: &Path) -> Self {
        #[cfg(windows)]
        {
            Self {
                bundle: Some(windows::Root::new(_root)),
                ..Self::detect()
            }
        }
        #[cfg(not(windows))]
        Self::detect()
    }

    /// Verifies a container backend with canaries and records the result.
    pub fn probe_container(&mut self, config: &ContainerConfig) {
        self.probe_container_with(config, &RealContainerProbe);
    }

    pub fn probe_container_with(&mut self, config: &ContainerConfig, probe: &dyn ContainerProbe) {
        let report = container_report(config, probe);
        self.caps.containers.retain(|(c, _)| c != config);
        self.caps.containers.push((config.clone(), report));
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// Recheck mutable, per-copy prerequisites for both doctor and command admission.
    pub fn current_capabilities(&self) -> std::borrow::Cow<'_, Capabilities> {
        self.capabilities_for(None)
    }

    fn capabilities_for(
        &self,
        _admission: Option<(&CancelToken, Instant)>,
    ) -> std::borrow::Cow<'_, Capabilities> {
        #[cfg(windows)]
        if let Some(root) = &self.bundle {
            let mut caps = self.caps.clone();
            caps.native = Some(root.report(_admission));
            return std::borrow::Cow::Owned(caps);
        }
        std::borrow::Cow::Borrowed(&self.caps)
    }

    pub fn select(&self, spec: &SandboxSpec) -> Result<Selection, SandboxError> {
        self.current_capabilities().select(spec)
    }

    fn launch(
        &self,
        spec: &SandboxSpec,
        cmd: &CommandSpec,
        admission: Option<(&CancelToken, Instant)>,
    ) -> Result<(Launch, bool), SandboxError> {
        if spec.unsandboxed {
            let mut cmd = cmd.clone();
            if let Some(dir) = &spec.temp_dir {
                let dir = prepare_temp_dir(dir)?;
                cmd.env.extend(temp_env(&dir, cfg!(target_os = "macos")));
            }
            return Ok((exec::unsandboxed(&cmd), false));
        }
        let selection = self.capabilities_for(admission).select(spec)?;
        #[cfg(windows)]
        if selection.backend == BackendKind::Windows {
            // Never create or pass a path in state/tmp to the AppContainer.
            let root = self
                .bundle
                .as_ref()
                .ok_or_else(|| windows::unavailable("no bundle selected"))?;
            return Ok((windows::prepare(root.path()?, spec, cmd)?, false));
        }
        let container_config = match &spec.container {
            ContainerPolicy::Fallback(c) | ContainerPolicy::Only(c) => Some(c),
            ContainerPolicy::Never => None,
        };
        let mut cmd = cmd.clone();
        // A shell that can't list its folder has only this to tell it where it is.
        cmd.env
            .push(("PWD".into(), cmd.cwd.to_string_lossy().into()));
        if let Some(dir) = &spec.temp_dir {
            let dir = prepare_temp_dir(dir)?;
            if !matches!(selection.backend, BackendKind::Container { .. }) {
                cmd.env.extend(temp_env(&dir, cfg!(target_os = "macos")));
            }
        }
        let cmd = &cmd;
        let launch = match (&selection.backend, container_config) {
            (BackendKind::Container { .. }, Some(config)) => container::prepare(config, spec, cmd)?,
            (BackendKind::Seatbelt, _) => seatbelt::prepare(spec, cmd)?,
            #[cfg(target_os = "linux")]
            (BackendKind::Landlock, _) => landlock::prepare(spec, cmd)?,
            (other, _) => {
                return Err(SandboxError::Unavailable {
                    missing: vec![format!("backend {} cannot run on this host", other.name())],
                });
            }
        };
        Ok((launch, selection.fell_back))
    }

    /// Runs `cmd` to completion under `spec`, honoring the timeout and `cancel`.
    pub fn run(
        &self,
        spec: &SandboxSpec,
        cmd: &CommandSpec,
        cancel: &CancelToken,
        overflow_dir: Option<&Path>,
    ) -> Result<RunOutput, SandboxError> {
        #[cfg(windows)]
        let deadline = (!spec.unsandboxed).then(|| {
            let end = Instant::now() + std::time::Duration::from_millis(spec.limits.timeout_ms);
            cmd.deadline.map_or(end, |until| until.min(end))
        });
        #[cfg(not(windows))]
        let deadline = None;
        let (launch, fell_back) = self.launch(spec, cmd, deadline.map(|end| (cancel, end)))?;
        exec::run_until(
            launch,
            fell_back,
            &spec.limits,
            cancel,
            overflow_dir,
            deadline,
        )
    }

    /// Starts `cmd` under `spec` with output appended to `log` and returns at once. The child
    /// leads its own process group, so it outlives this process and can be killed as a tree.
    pub fn spawn_detached(
        &self,
        spec: &SandboxSpec,
        cmd: &CommandSpec,
        log: &Path,
    ) -> Result<Detached, SandboxError> {
        let (launch, fell_back) = self.launch(spec, cmd, None)?;
        exec::spawn_detached(launch, fell_back, log, cmd.held)
    }
}
