//! Windows. A Job Object gives process-tree termination and memory limits; it is not network
//! isolation. Filesystem and network confinement need an AppContainer launch (and, for the
//! network, a firewall rule scoped to the container SID). This build ships no native
//! AppContainer launcher, so the probe reports those guarantees as missing and a profile that
//! needs them fails closed (or falls back to a verified container).

use crate::exec::Launch;
use crate::probe::WindowsProbe;
use crate::spec::{CommandSpec, SandboxError, SandboxSpec};

/// Only the daemon holds the job handle. Windows closes it even on a forced exit, stopping
/// the shell and every descendant without having to find them again by pid.
#[cfg(windows)]
pub(crate) fn spawn_foreground(
    command: &mut std::process::Command,
) -> std::io::Result<(std::process::Child, std::os::windows::io::OwnedHandle)> {
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::{ChildExt, CommandExt};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{CREATE_SUSPENDED, ResumeThread};

    // SAFETY: null attributes and name create an unnamed, non-inheritable job. On success
    // this is its only handle and we transfer ownership exactly once.
    #[allow(unsafe_code)]
    let job = unsafe {
        let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(handle)
    };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the job stays open and the buffer is the requested structure and size.
    #[allow(unsafe_code)]
    let configured = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    };
    if configured == 0 {
        return Err(io::Error::last_os_error());
    }

    // Suspend at creation so even the first instruction runs inside the job.
    let mut child = command.creation_flags(CREATE_SUSPENDED).spawn()?;
    // SAFETY: the job, process and primary thread handles are borrowed from their live owners.
    #[allow(unsafe_code)]
    let resumed = unsafe {
        if AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) == 0 {
            Err(io::Error::last_os_error())
        } else {
            match ResumeThread(child.main_thread_handle().as_raw_handle()) {
                1 => Ok(()),
                u32::MAX => Err(io::Error::last_os_error()),
                count => Err(io::Error::other(format!(
                    "unexpected suspend count {count}"
                ))),
            }
        }
    };
    if let Err(error) = resumed {
        child.kill()?;
        child.wait()?;
        return Err(error);
    }
    Ok((child, job))
}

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
