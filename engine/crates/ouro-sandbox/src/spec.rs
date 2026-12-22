//! The sandbox contract: what a profile asks for, what a backend can guarantee, and the typed
//! refusal when the two do not match.

use ouro_core::policy::OwnerExecution;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The `PATH` every sandboxed child gets, after any of the owner's tool directories.
pub const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// The owner's tool directories that exist on this host, in lookup order: Homebrew's, the
/// user's own installs under `home`, then `/usr/local/bin`.
pub fn owner_tool_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/opt/homebrew/bin")];
    if let Some(home) = home {
        dirs.push(home.join(".local/bin"));
    }
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs.retain(|d| d.is_dir());
    dirs
}

/// The child's `PATH`: `tool_dirs` first, then [`SYSTEM_PATH`].
pub fn child_path(tool_dirs: &[PathBuf]) -> String {
    tool_dirs
        .iter()
        .map(|d| d.to_string_lossy().into_owned())
        .chain([SYSTEM_PATH.to_string()])
        .collect::<Vec<_>>()
        .join(":")
}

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
    pub read_paths: Vec<PathBuf>,
    pub write_paths: Vec<PathBuf>,
    pub network: NetworkScope,
    pub limits: Limits,
    pub container: ContainerPolicy,
    /// What the owner's own commands may also reach (process list, their `PATH`, their
    /// Keychain). Granted only through [`OwnerExecution::for_trust`]; the strict sandbox by
    /// default. The macOS Seatbelt backend applies it; the other backends keep the strict profile.
    #[serde(default)]
    pub owner: OwnerExecution,
    /// Where the child's temp files go, since the machine's `/tmp` is outside every profile.
    #[serde(default)]
    pub temp_dir: Option<PathBuf>,
}

impl SandboxSpec {
    /// A deny-everything profile: system libraries and nothing else readable, no writes, no
    /// network.
    pub fn locked_down(profile: &str) -> Self {
        Self {
            profile: profile.into(),
            read_paths: Vec::new(),
            write_paths: Vec::new(),
            network: NetworkScope::Deny,
            limits: Limits::default(),
            container: ContainerPolicy::Never,
            owner: OwnerExecution::SANDBOXED,
            temp_dir: None,
        }
    }

    pub fn reads(mut self, path: impl Into<PathBuf>) -> Self {
        self.read_paths.push(path.into());
        self
    }

    pub fn writes(mut self, path: impl Into<PathBuf>) -> Self {
        self.write_paths.push(path.into());
        self
    }

    /// Makes `path` writable and the child's temp folder, created at launch.
    pub fn temp_dir(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        self.temp_dir = Some(path.clone());
        self.writes(path)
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

    pub fn owner_execution(mut self, owner: OwnerExecution) -> Self {
        self.owner = owner;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// The child sees exactly these variables plus a minimal `PATH`.
    pub env: Vec<(String, String)>,
    /// Stable container name so a later process can kill the container; ignored natively.
    pub container_name: Option<String>,
}

impl CommandSpec {
    pub fn new(program: &str, args: &[&str], cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: cwd.into(),
            env: Vec::new(),
            container_name: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackendKind {
    Seatbelt,
    Landlock,
    Windows,
    Container { runtime: ContainerRuntime },
}

impl BackendKind {
    pub fn name(&self) -> String {
        match self {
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
    #[error("sandbox unavailable: {}", .missing.join("; "))]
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
