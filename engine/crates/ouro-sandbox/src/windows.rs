//! Windows. A Job Object gives process-tree termination and memory limits; it is not network
//! isolation. Filesystem and network confinement need an AppContainer launch (and, for the
//! network, a firewall rule scoped to the container SID). This build ships no native
//! AppContainer launcher, so the probe reports those guarantees as missing and a profile that
//! needs them fails closed (or falls back to a verified container).

use crate::exec::Launch;
use crate::probe::WindowsProbe;
use crate::spec::{CommandSpec, SandboxError, SandboxSpec};

#[cfg(windows)]
use windows_spawn::{Child, Command, Job, SpawnOptions, Stdio, SuspendedChild};

/// PROC_THREAD_ATTRIBUTE_JOB_LIST puts the child in the job as part of CreateProcess.
/// Even a crash before resume cannot leave an unassigned suspended process behind.
#[cfg(windows)]
fn create_suspended(command: &std::process::Command) -> std::io::Result<(SuspendedChild, Job)> {
    let job = Job::create()?;
    job.set_kill_on_close(true)?;
    let mut spawn = Command::new(command.get_program());
    spawn
        .args(command.get_args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = command.get_current_dir() {
        spawn.current_dir(dir);
    }
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            spawn.env(key, value);
        } else {
            spawn.env_remove(key);
        }
    }
    let child = spawn.spawn_suspended_with(SpawnOptions::new().job(&job))?;
    Ok((child, job))
}

#[cfg(windows)]
pub(crate) fn spawn_foreground(command: &std::process::Command) -> std::io::Result<(Child, Job)> {
    let (child, job) = create_suspended(command)?;
    Ok((child.resume()?, job))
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

#[cfg(all(windows, test))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::create_suspended;
    use std::fs;
    use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, TerminateProcess, WaitForSingleObject,
    };

    #[test]
    #[ignore = "the startup test kills this owner before it resumes the child"]
    fn startup_owner() {
        if !std::path::Path::new("fixture").is_file() {
            return;
        }
        let mut command = Command::new("cmd");
        command.args(["/C", "echo ran>marker"]);
        let (child, job) = create_suspended(&command).unwrap();
        let process = child.as_handle().as_raw_handle();
        let mut member = 0;
        // SAFETY: the returned process and job are still owned here. Clean up the exact
        // suspended child ourselves if a regression left it outside the job.
        #[allow(unsafe_code)]
        unsafe {
            if IsProcessInJob(process, job.as_handle().as_raw_handle(), &mut member) == 0
                || member == 0
            {
                assert_ne!(TerminateProcess(process, 1), 0);
                assert_eq!(WaitForSingleObject(process, 5000), WAIT_OBJECT_0);
                fs::write("outside", b"uncontained").unwrap();
                return;
            }
        }
        fs::write("starting", child.id().to_string()).unwrap();
        fs::rename("starting", "ready").unwrap();
        // EOF if our test goes away instead of killing us.
        std::io::stdin().read_line(&mut String::new()).unwrap();
    }

    #[test]
    fn owner_death_at_creation_leaves_no_suspended_command() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("fixture"), "startup").unwrap();
        let mut owner = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "windows::tests::startup_owner"])
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let ready = dir.path().join("ready");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !ready.exists() && Instant::now() < deadline && owner.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let process = fs::read_to_string(ready).ok().map(|s| {
            // SAFETY: the owner holds this exact suspended child alive. We request only
            // permission to wait and own any non-null handle returned by OpenProcess.
            #[allow(unsafe_code)]
            unsafe {
                let raw = OpenProcess(PROCESS_SYNCHRONIZE, 0, s.parse().unwrap());
                assert!(!raw.is_null());
                let handle = OwnedHandle::from_raw_handle(raw);
                assert_eq!(WaitForSingleObject(raw, 0), WAIT_TIMEOUT);
                handle
            }
        });
        owner.kill().unwrap();
        owner.wait().unwrap();
        assert!(
            !dir.path().join("outside").exists(),
            "the child exists outside the job before assignment"
        );
        let process = process.expect("the owner did not reach the creation boundary");
        // SAFETY: the process handle is valid for the entire wait.
        #[allow(unsafe_code)]
        unsafe {
            assert_eq!(
                WaitForSingleObject(process.as_raw_handle(), 5000),
                WAIT_OBJECT_0
            );
        }
        assert!(!dir.path().join("marker").exists());
    }
}
