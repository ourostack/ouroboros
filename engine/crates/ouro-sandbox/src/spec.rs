//! The sandbox contract: what a profile asks for, what a backend can guarantee, and the typed
//! refusal when the two do not match.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// The `PATH` every sandboxed child gets; macOS adds a folder with `timeout`.
pub const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkScope {
    /// No outbound or inbound network of any kind.
    Deny,
    /// Only loopback (the sandbox egress proxy).
    Loopback,
    /// No network confinement requested.
    Unrestricted,
}

/// One thing a profile can require and a backend can (or cannot) enforce.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Guarantee {
    /// Reads and writes limited to the declared allowlists.
    FilesystemScope,
    /// No network at all ([`NetworkScope::Deny`]) is enforced.
    NetworkScope,
    /// Only loopback is reachable ([`NetworkScope::Loopback`]) is enforced.
    LoopbackNetwork,
    /// The whole process tree dies on timeout or cancel.
    ProcessTreeKill,
    /// The requested memory cap is enforced.
    MemoryCap,
}

impl Guarantee {
    pub fn label(self) -> &'static str {
        match self {
            Guarantee::FilesystemScope => "filesystem scope",
            Guarantee::NetworkScope => "network denial",
            Guarantee::LoopbackNetwork => "loopback-only network",
            Guarantee::ProcessTreeKill => "process-tree kill",
            Guarantee::MemoryCap => "memory cap",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerRuntime {
    Docker,
    Podman,
}

impl ContainerRuntime {
    pub fn binary(self) -> &'static str {
        match self {
            ContainerRuntime::Docker => "docker",
            ContainerRuntime::Podman => "podman",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ContainerConfig {
    pub runtime: ContainerRuntime,
    /// An image that already exists locally and carries `sh`; the sandbox never pulls.
    pub image: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerPolicy {
    /// Native confinement or nothing.
    Never,
    /// Native first; a verified container only when native cannot meet the profile.
    Fallback(ContainerConfig),
    /// Always the container.
    Only(ContainerConfig),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub timeout_ms: u64,
    /// Characters of each stream returned inline; the rest goes to the overflow artifact.
    pub max_output_chars: usize,
    /// Upper bound on bytes captured per stream (inline plus overflow artifact).
    pub max_capture_bytes: usize,
    pub memory_bytes: Option<u64>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout_ms: 120_000,
            max_output_chars: 32_000,
            max_capture_bytes: 4 * 1024 * 1024,
            memory_bytes: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSpec {
    pub profile: String,
    /// These and `write_paths` are real paths: a launch refuses one that is, or is under, a link.
    pub read_paths: Vec<PathBuf>,
    pub write_paths: Vec<PathBuf>,
    /// Folders a command may list but not read whole, for one that is read only in part.
    #[serde(default)]
    pub list_paths: Vec<PathBuf>,
    pub network: NetworkScope,
    pub limits: Limits,
    pub container: ContainerPolicy,
    /// Runs the command as the owner's own terminal would, with no confinement: every file, the
    /// keychain and the network. The scopes above and `container` don't apply then.
    #[serde(default)]
    pub unsandboxed: bool,
    /// Where the child's temp files go, since the machine's `/tmp` is outside every profile.
    #[serde(default)]
    pub temp_dir: Option<PathBuf>,
    /// A guest's command. It can make no symbolic link or named pipe, nor move one, so whatever
    /// opens a path after it, this sandbox or a tool outside it, can't be led elsewhere or left
    /// waiting. On macOS it also starts only [`crate::GUEST_PROGRAMS`]. A container
    /// doesn't enforce either.
    #[serde(default)]
    pub guest: bool,
}

impl SandboxSpec {
    /// A deny-everything profile: system libraries and nothing else readable, no writes, no
    /// network.
    pub fn locked_down(profile: &str) -> Self {
        Self {
            profile: profile.into(),
            read_paths: Vec::new(),
            list_paths: Vec::new(),
            write_paths: Vec::new(),
            network: NetworkScope::Deny,
            limits: Limits::default(),
            container: ContainerPolicy::Never,
            unsandboxed: false,
            temp_dir: None,
            guest: false,
        }
    }

    /// No confinement at all: see [`SandboxSpec::unsandboxed`].
    pub fn unsandboxed(profile: &str) -> Self {
        Self {
            unsandboxed: true,
            ..Self::locked_down(profile)
        }
    }

    /// Makes the folder or file `path` leads to now readable.
    pub fn reads(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        self.read_paths.push(path.canonicalize().unwrap_or(path));
        self
    }

    /// Makes the folder or file `path` leads to now writable.
    pub fn writes(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        self.write_paths.push(path.canonicalize().unwrap_or(path));
        self
    }

    /// Makes `path`, a real path, writable and the child's temp folder, created at launch.
    pub fn temp_dir(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        self.temp_dir = Some(path.clone());
        self.write_paths.push(path);
        self
    }

    pub fn network(mut self, scope: NetworkScope) -> Self {
        self.network = scope;
        self
    }

    pub fn container(mut self, policy: ContainerPolicy) -> Self {
        self.container = policy;
        self
    }

    pub fn timeout_ms(mut self, ms: u64) -> Self {
        self.limits.timeout_ms = ms;
        self
    }

    pub fn required_guarantees(&self) -> BTreeSet<Guarantee> {
        let mut need = BTreeSet::from([Guarantee::FilesystemScope, Guarantee::ProcessTreeKill]);
        match self.network {
            NetworkScope::Deny => {
                need.insert(Guarantee::NetworkScope);
            }
            NetworkScope::Loopback => {
                need.insert(Guarantee::LoopbackNetwork);
            }
            NetworkScope::Unrestricted => {}
        }
        if self.limits.memory_bytes.is_some() {
            need.insert(Guarantee::MemoryCap);
        }
        need
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// The child sees exactly these variables plus a minimal `PATH`.
    pub env: Vec<(String, String)>,
    /// The Windows foreground turn's deadline, including AppContainer admission.
    #[cfg(windows)]
    #[serde(skip)]
    pub deadline: Option<std::time::Instant>,
    /// Stable container name so a later process can kill the container; ignored natively.
    pub container_name: Option<String>,
    #[cfg(windows)]
    pub(crate) windows_shell_source: Option<String>,
    /// [`Sandbox::spawn_detached`](crate::Sandbox::spawn_detached) gives it a pipe to read, which
    /// closes if this process ends, and not an empty input.
    pub held: bool,
}

impl CommandSpec {
    pub fn new(program: &str, args: &[&str], cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: cwd.into(),
            env: Vec::new(),
            #[cfg(windows)]
            deadline: None,
            container_name: None,
            #[cfg(windows)]
            windows_shell_source: None,
            held: false,
        }
    }

    /// Shell source is explicit: ordinary `cmd` argument lists keep their normal argv encoding.
    #[cfg(windows)]
    pub fn windows_shell(source: &str, cwd: impl Into<PathBuf>) -> Self {
        let mut command = Self::new("cmd", &["/C", source], cwd);
        command.windows_shell_source = Some(source.into());
        command
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackendKind {
    /// No sandbox: the command ran as the owner's own terminal would run it.
    Unsandboxed,
    Seatbelt,
    Landlock,
    Windows,
    Container {
        runtime: ContainerRuntime,
    },
}

impl BackendKind {
    pub fn name(&self) -> String {
        match self {
            BackendKind::Unsandboxed => "none".into(),
            BackendKind::Seatbelt => "seatbelt".into(),
            BackendKind::Landlock => "landlock".into(),
            BackendKind::Windows => "windows".into(),
            BackendKind::Container { runtime } => format!("container-{}", runtime.binary()),
        }
    }
}

/// What the probe found for one backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendReport {
    pub kind: BackendKind,
    pub guarantees: BTreeSet<Guarantee>,
    /// Why each absent guarantee is absent, in plain words (feeds `ouro doctor`).
    pub missing: BTreeMap<Guarantee, String>,
    /// What was observed (ABI version, tool paths) even when everything works.
    pub notes: Vec<String>,
}

impl BackendReport {
    pub fn can_meet(&self, need: &BTreeSet<Guarantee>) -> bool {
        need.is_subset(&self.guarantees)
    }
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum SandboxError {
    /// A required guarantee cannot be enforced here; nothing was run.
    #[error(
        "sandbox unavailable: {}. Fix: `ouro-v2 doctor` shows what this machine lacks; a turn from the owner's own chat (Family trust) needs no sandbox.",
        .missing.join("; ")
    )]
    Unavailable { missing: Vec<String> },
    #[error("invalid sandbox spec: {0}")]
    InvalidSpec(String),
    #[error("could not start the sandboxed command: {0}")]
    Spawn(String),
    #[error("could not finish the command's process group: {0}")]
    Cleanup(String),
}

impl SandboxError {
    pub fn code(&self) -> &'static str {
        match self {
            SandboxError::Unavailable { .. } => "sandbox_unavailable",
            SandboxError::InvalidSpec(_) => "sandbox_invalid_spec",
            SandboxError::Spawn(_) => "sandbox_spawn_failed",
            SandboxError::Cleanup(_) => "sandbox_cleanup_failed",
        }
    }
}
