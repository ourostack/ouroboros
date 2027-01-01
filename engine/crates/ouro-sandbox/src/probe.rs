//! Capability probing. Every backend turns observations from a small probe trait into a
//! [`BackendReport`]; real probes run canary processes, tests inject scripted ones. A
//! guarantee is claimed only when a canary proved it.

use crate::spec::{
    BackendKind, BackendReport, ContainerConfig, ContainerPolicy, Guarantee, SandboxError,
    SandboxSpec,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// What a canary process observed under a profile that forbids everything but one scratch
/// directory. `None` means the canary could not run that check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CanaryResult {
    pub allowed_write_works: bool,
    pub read_denied: bool,
    pub write_denied: bool,
    pub network_denied: Option<bool>,
    pub loopback_allowed: Option<bool>,
    pub detail: String,
}

impl CanaryResult {
    fn filesystem_enforced(&self) -> bool {
        self.allowed_write_works && self.read_denied && self.write_denied
    }
}

pub trait SeatbeltProbe {
    fn sandbox_exec_present(&self) -> bool;
    fn canary(&self) -> CanaryResult;
}

pub trait LandlockProbe {
    /// The ABI version the kernel reports, or why it reports none.
    fn abi_version(&self) -> Result<u32, String>;
    fn seccomp_available(&self) -> bool;
    fn memory_rlimit_available(&self) -> bool;
    fn canary(&self) -> CanaryResult;
}

pub trait WindowsProbe {
    fn process_tree_kill(&self) -> bool;
    fn app_container(&self) -> bool;
    fn restricted_token(&self) -> bool;
    fn firewall_rule(&self) -> bool;
    fn job_memory_limit(&self) -> bool;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainerObservation {
    pub runtime_ready: bool,
    pub image_present: bool,
    /// Canary run: the root filesystem was read-only and only the allowlisted bind was writable.
    pub rootfs_read_only: bool,
    pub network_none: bool,
    pub detail: String,
}

pub trait ContainerProbe {
    fn observe(&self, config: &ContainerConfig) -> ContainerObservation;
}

fn report(kind: BackendKind) -> BackendReport {
    BackendReport {
        kind,
        guarantees: BTreeSet::new(),
        missing: BTreeMap::new(),
        notes: Vec::new(),
    }
}

const ALL: [Guarantee; 5] = [
    Guarantee::FilesystemScope,
    Guarantee::NetworkScope,
    Guarantee::LoopbackNetwork,
    Guarantee::ProcessTreeKill,
    Guarantee::MemoryCap,
];

impl BackendReport {
    fn grant(&mut self, g: Guarantee) {
        self.guarantees.insert(g);
        self.missing.remove(&g);
    }

    fn gap(&mut self, g: Guarantee, why: &str) {
        if !self.guarantees.contains(&g) {
            self.missing.insert(g, why.into());
        }
    }

    fn gap_all(&mut self, why: &str) {
        for g in ALL {
            self.gap(g, why);
        }
    }
}

pub fn seatbelt_report(probe: &dyn SeatbeltProbe) -> BackendReport {
    let mut r = report(BackendKind::Seatbelt);
    if !probe.sandbox_exec_present() {
        r.gap_all("seatbelt: /usr/bin/sandbox-exec is not present");
        return r;
    }
    let c = probe.canary();
    if !c.detail.is_empty() {
        r.notes.push(c.detail.clone());
    }
    let fs = c.filesystem_enforced();
    if fs {
        r.grant(Guarantee::FilesystemScope);
    }
    r.gap(
        Guarantee::FilesystemScope,
        "seatbelt: the canary did not show reads and writes outside the allowlist denied",
    );
    if fs && c.network_denied == Some(true) {
        r.grant(Guarantee::NetworkScope);
    }
    r.gap(
        Guarantee::NetworkScope,
        "seatbelt: the canary did not show outbound connections denied",
    );
    if fs && c.loopback_allowed == Some(true) {
        r.grant(Guarantee::LoopbackNetwork);
    }
    r.gap(
        Guarantee::LoopbackNetwork,
        "seatbelt: the canary did not show loopback reachable under a loopback profile",
    );
    r.grant(Guarantee::ProcessTreeKill);
    r.gap(
        Guarantee::MemoryCap,
        "seatbelt: memory caps are not enforceable on macOS",
    );
    r
}

pub fn landlock_report(probe: &dyn LandlockProbe) -> BackendReport {
    let mut r = report(BackendKind::Landlock);
    match probe.abi_version() {
        Ok(abi) => {
            r.notes.push(format!("landlock ABI v{abi}"));
            if abi >= 4 {
                r.notes
                    .push("kernel also supports Landlock TCP rights".into());
            }
            let c = probe.canary();
            if !c.detail.is_empty() {
                r.notes.push(c.detail.clone());
            }
            let fs = c.filesystem_enforced();
            if fs {
                r.grant(Guarantee::FilesystemScope);
            }
            r.gap(
                Guarantee::FilesystemScope,
                "landlock: the canary did not show reads and writes outside the allowlist denied",
            );
            if !probe.seccomp_available() {
                r.gap(
                    Guarantee::NetworkScope,
                    "landlock: seccomp-bpf is not available, so network denial cannot be enforced",
                );
            } else if fs && c.network_denied == Some(true) {
                r.grant(Guarantee::NetworkScope);
            } else {
                r.gap(
                    Guarantee::NetworkScope,
                    "landlock: the canary did not show network sockets denied",
                );
            }
            if probe.memory_rlimit_available() {
                r.grant(Guarantee::MemoryCap);
            }
        }
        Err(why) => {
            let msg = format!("landlock: the kernel reports no usable ABI ({why})");
            for g in [
                Guarantee::FilesystemScope,
                Guarantee::NetworkScope,
                Guarantee::MemoryCap,
            ] {
                r.gap(g, &msg);
            }
        }
    }
    r.grant(Guarantee::ProcessTreeKill);
    r.gap(
        Guarantee::LoopbackNetwork,
        "landlock: loopback-only network cannot be expressed; use a container or deny network",
    );
    r
}

/// A Job Object alone is never network isolation: network denial needs both the AppContainer
/// and the per-SID firewall rule.
pub fn windows_report(probe: &dyn WindowsProbe) -> BackendReport {
    let mut r = report(BackendKind::Windows);
    if probe.process_tree_kill() {
        r.grant(Guarantee::ProcessTreeKill);
    }
    r.gap(
        Guarantee::ProcessTreeKill,
        "windows: process-tree termination is not available",
    );
    if probe.job_memory_limit() {
        r.grant(Guarantee::MemoryCap);
    }
    r.gap(
        Guarantee::MemoryCap,
        "windows: Job Object memory limits are not available",
    );
    if probe.restricted_token() && probe.app_container() {
        r.grant(Guarantee::FilesystemScope);
    }
    r.gap(
        Guarantee::FilesystemScope,
        "windows: filesystem scope needs a Restricted Token plus AppContainer launch, which is not available",
    );
    if probe.app_container() && probe.firewall_rule() {
        r.grant(Guarantee::NetworkScope);
    }
    r.gap(
        Guarantee::NetworkScope,
        "windows: network denial needs AppContainer isolation and a firewall rule scoped to its SID; a Job Object alone is not network isolation",
    );
    r.gap(
        Guarantee::LoopbackNetwork,
        "windows: loopback-only network needs the egress-proxy firewall rule, which is not available",
    );
    r
}

pub fn container_report(config: &ContainerConfig, probe: &dyn ContainerProbe) -> BackendReport {
    let mut r = report(BackendKind::Container {
        runtime: config.runtime,
    });
    let o = probe.observe(config);
    if !o.detail.is_empty() {
        r.notes.push(o.detail.clone());
    }
    let name = config.runtime.binary();
    if !o.runtime_ready {
        r.gap_all(&format!(
            "container: `{name}` is not installed or its daemon is not reachable"
        ));
        return r;
    }
    if !o.image_present {
        r.gap_all(&format!(
            "container: image `{}` is not present locally (the sandbox never pulls)",
            config.image
        ));
        return r;
    }
    if o.rootfs_read_only {
        r.grant(Guarantee::FilesystemScope);
    }
    r.gap(
        Guarantee::FilesystemScope,
        "container: the canary did not show a read-only root filesystem",
    );
    if o.network_none {
        r.grant(Guarantee::NetworkScope);
    }
    r.gap(
        Guarantee::NetworkScope,
        "container: the canary did not show `--network none` isolating the container",
    );
    r.grant(Guarantee::ProcessTreeKill);
    r.grant(Guarantee::MemoryCap);
    r.gap(
        Guarantee::LoopbackNetwork,
        "container: loopback-only network cannot be expressed",
    );
    r
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOs {
    Macos,
    Linux,
    Windows,
    Other,
}

impl HostOs {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            HostOs::Macos
        } else if cfg!(target_os = "linux") {
            HostOs::Linux
        } else if cfg!(windows) {
            HostOs::Windows
        } else {
            HostOs::Other
        }
    }
}

/// Everything the probes found on this host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub os: HostOs,
    pub native: Option<BackendReport>,
    pub containers: Vec<(ContainerConfig, BackendReport)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub backend: BackendKind,
    /// True when native confinement could not meet the profile and a verified container did.
    pub fell_back: bool,
    pub native_missing: Vec<String>,
}

fn unmet(report: &BackendReport, need: &BTreeSet<Guarantee>) -> Vec<String> {
    let mut gaps: Vec<_> = need
        .difference(&report.guarantees)
        .map(|g| match report.missing.get(g) {
            Some(why) => why.clone(),
            None => format!("{} cannot enforce {}", report.kind.name(), g.label()),
        })
        .collect();
    gaps.dedup();
    gaps
}

impl Capabilities {
    pub fn container(&self, config: &ContainerConfig) -> Option<&BackendReport> {
        self.containers
            .iter()
            .find(|(c, _)| c == config)
            .map(|(_, r)| r)
    }

    /// Picks the backend that meets every guarantee the profile requires, or refuses with the
    /// named gaps. There is no partial or silent downgrade.
    pub fn select(&self, spec: &SandboxSpec) -> Result<Selection, SandboxError> {
        let need = spec.required_guarantees();
        let native_gaps = match &self.native {
            Some(r) if r.can_meet(&need) => None,
            Some(r) => Some(unmet(r, &need)),
            None => Some(vec!["no native sandbox backend exists for this OS".into()]),
        };
        let container_choice = |config: &ContainerConfig| -> Result<Selection, Vec<String>> {
            match self.container(config) {
                Some(r) if r.can_meet(&need) => Ok(Selection {
                    backend: r.kind.clone(),
                    fell_back: true,
                    native_missing: Vec::new(),
                }),
                Some(r) => Err(unmet(r, &need)),
                None => Err(vec![format!(
                    "container backend `{}` was not probed",
                    config.runtime.binary()
                )]),
            }
        };
        match (&spec.container, native_gaps) {
            (ContainerPolicy::Only(config), _) => container_choice(config)
                .map(|mut s| {
                    s.fell_back = false;
                    s
                })
                .map_err(|missing| SandboxError::Unavailable { missing }),
            (_, None) => self
                .native
                .as_ref()
                .map(|r| Selection {
                    backend: r.kind.clone(),
                    fell_back: false,
                    native_missing: Vec::new(),
                })
                .ok_or(SandboxError::Unavailable {
                    missing: vec!["no native sandbox backend exists for this OS".into()],
                }),
            (ContainerPolicy::Fallback(config), Some(native_missing)) => {
                match container_choice(config) {
                    Ok(mut s) => {
                        s.native_missing = native_missing;
                        Ok(s)
                    }
                    Err(mut container_missing) => {
                        let mut missing = native_missing;
                        missing.append(&mut container_missing);
                        Err(SandboxError::Unavailable { missing })
                    }
                }
            }
            (ContainerPolicy::Never, Some(missing)) => Err(SandboxError::Unavailable { missing }),
        }
    }

    /// Why a turn below Family trust has no shell on this machine, or `None` when it has one. It asks
    /// what starting a command asks ([`Self::select`]), so it can't say anything else.
    /// Always `None` on a Mac, where Seatbelt is part of the system: a check that fails there was
    /// itself run in a sandbox, which can't hold another.
    pub fn no_own_shell(&self) -> Option<String> {
        if self.os == HostOs::Macos {
            return None;
        }
        match self.select(&SandboxSpec::locked_down("workspace")) {
            Ok(_) => None,
            Err(SandboxError::Unavailable { missing }) => Some(missing.join("; ")),
            Err(other) => Some(other.to_string()),
        }
    }

    /// The `ouro doctor` view of these capabilities.
    pub fn to_json(&self) -> serde_json::Value {
        let one = |r: &BackendReport| {
            serde_json::json!({
                "backend": r.kind.name(),
                "guarantees": r.guarantees.iter().map(|g| g.label()).collect::<Vec<_>>(),
                "missing": r.missing.values().collect::<Vec<_>>(),
                "notes": r.notes,
            })
        };
        serde_json::json!({
            "os": self.os,
            "no_own_shell": self.no_own_shell(),
            "native": self.native.as_ref().map(one),
            "containers": self.containers.iter().map(|(c, r)| {
                let mut v = one(r);
                v["image"] = serde_json::json!(c.image);
                v
            }).collect::<Vec<_>>(),
        })
    }
}
