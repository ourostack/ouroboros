//! Windows. A Job Object gives process-tree termination; this build sets no memory limit on it,
//! and it is not network isolation. Filesystem and network confinement need an AppContainer
//! launch (and, for the network, a firewall rule scoped to the container SID). This build ships
//! no native AppContainer launcher, so the probe reports those guarantees as missing and a
//! profile that needs them fails closed (or falls back to a verified container).

use crate::exec::Launch;
use crate::probe::WindowsProbe;
use crate::spec::{CommandSpec, SandboxError, SandboxSpec};

#[cfg(windows)]
use windows_spawn::{Command, Job, SpawnOptions, Stdio, SuspendedChild};

/// Gives `command` its arguments. After `cmd /S /C` comes a whole command line, which `cmd` reads
/// by its own rules: quoted as one argument, each `"` in it would arrive as `\"` and break any path
/// with a space. `/S` has `cmd` take off the outer pair of quotes and leave the rest alone.
#[cfg(windows)]
pub(crate) fn pass_args(command: &mut std::process::Command, args: &[String]) {
    use std::os::windows::process::CommandExt;
    match args {
        [s, c, line] if s == "/S" && c == "/C" => {
            command.args([s, c]).raw_arg(format!("\"{line}\""));
        }
        args => {
            command.args(args);
        }
    }
}

/// PROC_THREAD_ATTRIBUTE_JOB_LIST puts the child in the job as part of CreateProcess.
/// Even a crash before resume cannot leave an unassigned suspended process behind.
#[cfg(windows)]
fn create_suspended(
    command: &std::process::Command,
    observation: Option<&Job>,
) -> std::io::Result<(SuspendedChild, Job)> {
    let job = Job::create()?;
    job.set_kill_on_close(true)?;
    let mut spawn = Command::new(command.get_program());
    match command.get_args().collect::<Vec<_>>()[..] {
        // As [`pass_args`] wrote it.
        [s, c, line] if s == "/S" && c == "/C" => spawn.args([s, c]).raw_arg(line),
        ref args => spawn.args(args),
    };
    spawn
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
    let mut options = SpawnOptions::new();
    if let Some(outer) = observation {
        options = options.job(outer);
    }
    let child = spawn.spawn_suspended_with(options.job(&job))?;
    Ok((child, job))
}

#[cfg(windows)]
pub(crate) fn prepare_foreground(
    command: &std::process::Command,
    cancel: &ouro_core::CancelToken,
    deadline: std::time::Instant,
) -> std::io::Result<(SuspendedChild, Job, Option<crate::winjob::Observer>)> {
    let scope = cancel.foreground_scope();
    let observation = scope.map(|_| Job::create()).transpose()?;
    let (child, job) = create_suspended(command, observation.as_ref())?;
    let observer = scope
        .zip(observation)
        .map(|(scope, outer)| crate::winjob::Observer::start(scope, outer, cancel, deadline))
        .transpose()?;
    Ok((child, job, observer))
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
    use crate::{CommandSpec, Sandbox, SandboxSpec};
    use ouro_core::CancelToken;
    use std::fs;
    use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, TerminateProcess, WaitForSingleObject,
    };

    fn observe(pid: u32) -> OwnedHandle {
        // SAFETY: the fixture announced this child. Only ask to wait, never to signal
        // a pid. Take ownership of the returned handle exactly once.
        #[allow(unsafe_code)]
        unsafe {
            let raw = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            assert!(!raw.is_null());
            let handle = OwnedHandle::from_raw_handle(raw);
            assert_eq!(WaitForSingleObject(raw, 0), WAIT_TIMEOUT);
            handle
        }
    }

    fn assert_exited(process: &OwnedHandle) {
        // SAFETY: the process handle is valid for the entire wait.
        #[allow(unsafe_code)]
        unsafe {
            assert_eq!(
                WaitForSingleObject(process.as_raw_handle(), 5000),
                WAIT_OBJECT_0
            );
        }
    }

    #[test]
    fn foreground_preserves_arguments_environment_directory_and_streams() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("working directory");
        fs::create_dir(&cwd).unwrap();
        fs::write(
            cwd.join("check.cmd"),
            "@echo off\r\nset /p unexpected=\r\nif not errorlevel 1 exit /b 2\r\necho [%~1][%~2][%~3]\r\n1>&2 echo %TEST_VALUE%\r\nexit /b 19\r\n",
        )
        .unwrap();
        // Some shells, Copilot's among them, have `cmd` find nothing in the current folder by its
        // bare name.
        for only_by_path in [false, true] {
            let args = ["/D", "/C", r".\check.cmd", "two words", "", r"trail\"];
            let mut cmd = CommandSpec::new("cmd", &args, &cwd);
            cmd.env
                .push(("TEST_VALUE".into(), "from environment".into()));
            if only_by_path {
                let name = "NoDefaultCurrentDirectoryInExePath";
                cmd.env.push((name.into(), "1".into()));
            }
            let result = Sandbox::detect()
                .run(
                    &SandboxSpec::unsandboxed("owner"),
                    &cmd,
                    &CancelToken::new(),
                    None,
                )
                .unwrap();
            assert_eq!(result.exit_code, Some(19), "{result:?}");
            assert_eq!(result.stdout.trim(), r"[two words][][trail\]");
            assert_eq!(result.stderr.trim(), "from environment");
        }
    }

    #[test]
    fn a_shell_command_keeps_its_quotes() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("two words");
        fs::create_dir(&folder).unwrap();
        let script = folder.join("say it.cmd");
        fs::write(&script, "@echo [%~1][%~2]\r\n").unwrap();
        let line = format!(r#""{}" "a b" c && echo "done""#, script.display());
        let cmd = CommandSpec::new("cmd", &["/S", "/C", &line], dir.path());
        let spec = SandboxSpec::unsandboxed("owner");
        let sandbox = Sandbox::detect();
        let ran = sandbox.run(&spec, &cmd, &CancelToken::new(), None).unwrap();
        let said = |text: &str| {
            text.lines()
                .map(|l| l.trim().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(said(&ran.stdout), ["[a b][c]", "\"done\""], "{ran:?}");
        let log = dir.path().join("log");
        let mut job = sandbox.spawn_detached(&spec, &cmd, &log).unwrap();
        job.child.wait().unwrap();
        assert_eq!(said(&fs::read_to_string(log).unwrap()), said(&ran.stdout));
    }

    #[test]
    fn cancelling_foreground_stops_the_child_holding_the_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = CommandSpec::new(
            "cmd",
            &[
                "/C",
                "powershell -NoProfile -NonInteractive -Command Set-Content -Encoding ascii leaf $PID; Start-Sleep -Seconds 30; Set-Content late ran",
            ],
            dir.path(),
        );
        let cancel = CancelToken::new();
        std::thread::scope(|scope| {
            let running = scope.spawn(|| {
                Sandbox::detect().run(&SandboxSpec::unsandboxed("owner"), &cmd, &cancel, None)
            });
            let deadline = Instant::now() + Duration::from_secs(30);
            let child = loop {
                if let Ok(text) = fs::read_to_string(dir.path().join("leaf"))
                    && text.ends_with('\n')
                {
                    break observe(text.trim().parse().unwrap());
                }
                assert!(!running.is_finished() && Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            };
            cancel.cancel();
            assert_exited(&child);
            let result = running.join().unwrap().unwrap();
            assert!(result.cancelled && !result.timed_out, "{result:?}");
            assert!(!dir.path().join("late").exists());
        });
    }

    #[test]
    #[ignore = "the startup test kills this owner before it resumes the child"]
    fn startup_owner() {
        if !std::path::Path::new("fixture").is_file() {
            return;
        }
        let mut command = Command::new("cmd");
        command.args(["/C", "echo ran>marker"]);
        let observation = windows_spawn::Job::create().unwrap();
        let (child, job) = create_suspended(&command, Some(&observation)).unwrap();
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
        let process = fs::read_to_string(ready)
            .ok()
            .map(|s| observe(s.parse().unwrap()));
        owner.kill().unwrap();
        owner.wait().unwrap();
        assert!(
            !dir.path().join("outside").exists(),
            "the child exists outside the job before assignment"
        );
        let process = process.expect("the owner did not reach the creation boundary");
        assert_exited(&process);
        assert!(!dir.path().join("marker").exists());
    }
}
