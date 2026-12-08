//! Windows. A Job Object gives process-tree termination and memory limits; it is not network
//! isolation. Filesystem and network confinement need an AppContainer launch (and, for the
//! network, a firewall rule scoped to the container SID). This build ships no native
//! AppContainer launcher, so the probe reports those guarantees as missing and a profile that
//! needs them fails closed (or falls back to a verified container).

use crate::exec::Launch;
use crate::probe::WindowsProbe;
use crate::spec::{CommandSpec, SandboxError, SandboxSpec};

pub struct RealWindowsProbe;

impl WindowsProbe for RealWindowsProbe {
    fn process_tree_kill(&self) -> bool {
        cfg!(windows)
    }

    fn app_container(&self) -> bool {
        false
    }

    fn restricted_token(&self) -> bool {
        false
    }

    fn firewall_rule(&self) -> bool {
        false
    }

    fn job_memory_limit(&self) -> bool {
        false
    }
}

pub fn prepare(_spec: &SandboxSpec, _cmd: &CommandSpec) -> Result<Launch, SandboxError> {
    Err(SandboxError::Unavailable {
        missing: vec![
            "windows: this build has no native AppContainer launcher; use the container backend"
                .into(),
        ],
    })
}
