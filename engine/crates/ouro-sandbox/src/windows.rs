//! Windows. A Job Object ends the process tree. It sets no memory limit here and grants no
//! network isolation. Only a bundle-bound shell can launch in an AppContainer without
//! network capabilities.

#[cfg(windows)]
use crate::exec::Launch;
use crate::probe::WindowsProbe;
use crate::spec::SandboxError;
#[cfg(windows)]
use crate::spec::{CommandSpec, SandboxSpec};

#[cfg(windows)]
use crate::{BackendKind, winlaunch};
#[cfg(windows)]
use ouro_core::CancelToken;
#[cfg(windows)]
use std::os::windows::io::{AsHandle, BorrowedHandle};
#[cfg(windows)]
use std::time::Instant;
#[cfg(windows)]
use std::{io, process::ExitStatus};
#[cfg(windows)]
use windows_spawn::{Command, Job, SpawnOptions, Stdio, SuspendedChild};

/// `/C` takes shell source, not a C-runtime argument. `/S` removes exactly our outer quote pair,
/// leaving the command's own quotes (including a leading quoted executable) untouched.
#[cfg(windows)]
pub(crate) fn unconfined_command(cmd: &CommandSpec) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut command = std::process::Command::new(&cmd.program);
    if let Some(script) = &cmd.windows_shell_source {
        command.args(["/S", "/C"]).raw_arg(format!("\"{script}\""));
    } else {
        command.args(&cmd.args);
    }
    command
}

#[cfg(windows)]
pub(crate) enum Prepared {
    Ordinary(SuspendedChild),
    Confined(winlaunch::Suspended),
}

#[cfg(windows)]
impl AsHandle for Prepared {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        match self {
            Self::Ordinary(child) => child.as_handle(),
            Self::Confined(child) => child.as_handle(),
        }
    }
}

#[cfg(windows)]
enum Process {
    Ordinary(windows_spawn::Child),
    Confined(winlaunch::Process),
}

#[cfg(windows)]
pub(crate) struct Child {
    process: Process,
    pub stdout: Option<Box<dyn io::Read + Send>>,
    pub stderr: Option<Box<dyn io::Read + Send>>,
}

#[cfg(windows)]
impl Prepared {
    pub fn resume(self) -> io::Result<Child> {
        match self {
            Self::Ordinary(child) => {
                let mut child = child.resume()?;
                Ok(Child {
                    stdout: child.stdout.take().map(|s| Box::new(s) as _),
                    stderr: child.stderr.take().map(|s| Box::new(s) as _),
                    process: Process::Ordinary(child),
                })
            }
            Self::Confined(child) => {
                let (process, stdout, stderr) = child.resume()?;
                Ok(Child {
                    process: Process::Confined(process),
                    stdout: Some(Box::new(stdout)),
                    stderr: Some(Box::new(stderr)),
                })
            }
        }
    }
}

#[cfg(windows)]
impl Child {
    pub fn id(&self) -> u32 {
        match &self.process {
            Process::Ordinary(p) => p.id(),
            Process::Confined(p) => p.pid,
        }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match &mut self.process {
            Process::Ordinary(p) => p.try_wait(),
            Process::Confined(p) => p.wait(0),
        }
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        match &mut self.process {
            Process::Ordinary(p) => p.wait(),
            Process::Confined(p) => p
                .wait(windows_sys::Win32::System::Threading::INFINITE)?
                .ok_or_else(|| io::Error::other("could not confirm command exit")),
        }
    }
}

/// PROC_THREAD_ATTRIBUTE_JOB_LIST puts the child in the job as part of CreateProcess.
/// Even a crash before resume cannot leave an unassigned suspended process behind.
#[cfg(windows)]
fn create_suspended(
    command: &std::process::Command,
    shell_source: Option<&str>,
    observation: Option<&Job>,
) -> std::io::Result<(SuspendedChild, Job)> {
    let job = Job::create()?;
    job.set_kill_on_close(true)?;
    let mut spawn = Command::new(command.get_program());
    if let Some(script) = shell_source {
        spawn.args(["/S", "/C"]).raw_arg(format!("\"{script}\""));
    } else {
        spawn.args(command.get_args());
    }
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
    launch: &Launch,
    cancel: &ouro_core::CancelToken,
    deadline: std::time::Instant,
) -> std::io::Result<(Prepared, Job, Option<crate::winjob::Observer>)> {
    let scope = cancel.foreground_scope();
    let observation = scope.map(|_| Job::create()).transpose()?;
    let (child, job) = if launch.backend == BackendKind::Windows {
        let job = Job::create()?;
        job.set_kill_on_close(true)?;
        let child = winlaunch::create(launch, &job, observation.as_ref())?;
        (Prepared::Confined(child), job)
    } else {
        let (child, job) = create_suspended(
            &launch.command,
            launch.windows_shell_source.as_deref(),
            observation.as_ref(),
        )?;
        (Prepared::Ordinary(child), job)
    };
    let observer = scope
        .zip(observation)
        .map(|(scope, outer)| crate::winjob::Observer::start(scope, outer, cancel, deadline))
        .transpose()?;
    Ok((child, job, observer))
}

pub struct RealWindowsProbe(pub bool);

impl WindowsProbe for RealWindowsProbe {
    fn process_tree_kill(&self) -> bool {
        cfg!(windows)
    }

    fn app_container(&self) -> bool {
        self.0
    }

    fn restricted_token(&self) -> bool {
        self.0
    }

    fn firewall_rule(&self) -> bool {
        self.0
    }

    fn job_memory_limit(&self) -> bool {
        false
    }
}

#[cfg(windows)]
pub(crate) struct Root {
    pinned: Result<(std::path::PathBuf, crate::WindowsFile), SandboxError>,
    checked: std::sync::OnceLock<()>,
}

#[cfg(windows)]
impl Root {
    pub fn new(root: &std::path::Path) -> Self {
        let pinned = crate::appcontainer::real_directory(root)
            .map_err(|e| unavailable(&e.to_string()))
            .and_then(|path| {
                let id = crate::windows_file(&path).map_err(|e| unavailable(&e.to_string()))?;
                Ok((path, id))
            });
        Self {
            pinned,
            checked: std::sync::OnceLock::new(),
        }
    }

    pub fn path(&self) -> Result<&std::path::Path, SandboxError> {
        let (path, id) = self.pinned.as_ref().map_err(Clone::clone)?;
        if crate::windows_file(path).ok().as_ref() != Some(id) {
            return Err(unavailable("bundle directory changed or is unavailable"));
        }
        Ok(path)
    }

    fn check(&self, admission: Option<(&CancelToken, Instant)>) -> Result<(), SandboxError> {
        let root = self.path()?;
        crate::appcontainer::Bundle::open(root, false)
            .and_then(|bundle| bundle.verify())
            .map_err(|e| unavailable(&e.to_string()))?;
        if self.checked.get().is_none() {
            canary(root, admission)?;
            let _ = self.checked.set(());
        }
        Ok(())
    }

    pub fn report(&self, admission: Option<(&CancelToken, Instant)>) -> crate::BackendReport {
        let check = self.check(admission);
        let mut report = crate::windows_report(&RealWindowsProbe(check.is_ok()));
        if let Err(e) = check {
            let detail = match e {
                SandboxError::Unavailable { missing } => missing.join("; "),
                other => other.to_string(),
            };
            for g in [
                crate::Guarantee::FilesystemScope,
                crate::Guarantee::NetworkScope,
            ] {
                report.missing.insert(g, detail.clone());
            }
        } else {
            report.notes.push("LPAC without network capabilities; loopback connection denied. Foreground only, no access to bundle contents.".into());
        }
        report
    }
}

#[cfg(windows)]
fn canary(
    root: &std::path::Path,
    admission: Option<(&CancelToken, Instant)>,
) -> Result<(), SandboxError> {
    use std::net::TcpListener;
    // This change, 2026-12-27: loopback should fail immediately. Allow 3 s for curl and
    // 10 s overall for a cold process start; a timeout is not proof of denial.
    let spec = SandboxSpec::locked_down("Windows isolation check").timeout_ms(10_000);
    let cancel = admission
        .map(|(token, _)| token.clone())
        .unwrap_or_default();
    let deadline = admission.map(|(_, end)| end);
    let run = |text: &str| {
        let launch = prepare(root, &spec, &CommandSpec::windows_shell(text, root))?;
        let out = crate::exec::run_until(launch, false, &spec.limits, &cancel, None, deadline)?;
        if out.cancelled
            || cancel.is_cancelled()
            || deadline.is_some_and(|end| Instant::now() >= end)
        {
            return Err(unavailable("isolation check cancelled or out of time"));
        }
        Ok(out)
    };
    // Compare as Unicode inside cmd. Its redirected stdout uses the system code page.
    let here = run(r#"if /i "%CD%"=="%PWD%" (echo here) else (exit /b 1)"#)?;
    if here.exit_code != Some(0) || here.timed_out || here.stdout.trim() != "here" {
        return Err(unavailable(&format!(
            "cmd could not confirm the bundle working directory (exit {:?}): {}",
            here.exit_code,
            here.stderr.trim()
        )));
    }
    // `ver` never consumes stdin. Redirection must not be able to open even the known
    // existing bundle manifest, and no file contents are printed or copied.
    let read = run("ver <agent.json")?;
    if read.exit_code != Some(1) || read.timed_out {
        return Err(unavailable(
            "could not confirm denial of bundle file access",
        ));
    }
    let error = |e: io::Error| unavailable(&format!("cannot check network isolation: {e}"));
    let listener = TcpListener::bind("127.0.0.1:0").map_err(error)?;
    listener.set_nonblocking(true).map_err(error)?;
    let addr = listener.local_addr().map_err(error)?;
    let command = format!("curl.exe -q --max-time 3 http://{addr}/");
    let result = run(&command)?;
    if result.exit_code != Some(7)
        || result.timed_out
        || !matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
    {
        return Err(unavailable(&format!(
            "could not confirm network denial (curl exit {:?}): {}",
            result.exit_code,
            result.stderr.trim()
        )));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn prepare(
    root: &std::path::Path,
    spec: &SandboxSpec,
    cmd: &CommandSpec,
) -> Result<Launch, SandboxError> {
    let cwd =
        crate::appcontainer::real_directory(&cmd.cwd).map_err(|e| unavailable(&e.to_string()))?;
    let ([flag, text], Some(source)) = (cmd.args.as_slice(), &cmd.windows_shell_source) else {
        return Err(unavailable(
            "expected explicit CommandSpec::windows_shell source",
        ));
    };
    if cwd != root
        || cmd.program != "cmd"
        || flag != "/C"
        || text != source
        || source.contains('\0')
        || cmd.env.iter().any(|(_, value)| value.contains('\0'))
        || spec.network != crate::NetworkScope::Deny
        || spec.limits.memory_bytes.is_some()
    {
        return Err(unavailable(
            "only foreground cmd commands at the bundle root without network access are supported",
        ));
    }
    let mut command = std::process::Command::new("cmd");
    command
        .current_dir(cwd)
        .env_clear()
        .envs(cmd.env.iter().map(|(k, v)| (k, v)));
    Ok(Launch {
        command,
        windows_shell_source: Some(source.clone()),
        backend: BackendKind::Windows,
        container: None,
    })
}

pub(crate) fn unavailable(reason: &str) -> SandboxError {
    SandboxError::Unavailable {
        missing: vec![format!("windows: {reason}")],
    }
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
    #[ignore = "changes a disposable AppContainer profile on the Windows CI runner"]
    fn windows_shell_cold_probes_share_the_commands_deadline_and_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cold.ouro");
        fs::create_dir_all(root.join("state")).unwrap();
        fs::write(root.join("agent.json"), "{}").unwrap();
        crate::install_windows_shell(&root).unwrap();
        let result = std::panic::catch_unwind(|| {
            let sandbox = Sandbox::for_bundle(&root);
            let checked = &sandbox.bundle.as_ref().unwrap().checked;
            let source = r#"echo "two words""#;
            let cmd = CommandSpec::windows_shell(source, &root);
            let spec = SandboxSpec::locked_down("workspace");
            let cancel = CancelToken::new();
            cancel.cancel();
            assert!(sandbox.run(&spec, &cmd, &cancel, None).is_err());
            assert!(checked.get().is_none(), "cancelled probes were cached");
            let live = CancelToken::new();
            let expired = spec.clone().timeout_ms(0);
            assert!(sandbox.run(&expired, &cmd, &live, None).is_err());
            assert!(checked.get().is_none(), "expired probes were cached");
            let mut late = cmd.clone();
            late.deadline = Some(Instant::now());
            assert!(sandbox.run(&spec, &late, &live, None).is_err());
            assert!(checked.get().is_none(), "the turn expired before admission");
            assert_eq!(
                sandbox.run(&spec, &cmd, &live, None).unwrap().stdout.trim(),
                r#""two words""#
            );
            assert!(checked.get().is_some());
            let generic = CommandSpec::new("cmd", &["/C", source], &root);
            let mut changed = cmd.clone();
            changed.args[1] = "echo different".into();
            for request in [&generic, &changed] {
                assert!(matches!(
                    sandbox.run(&spec, request, &live, None),
                    Err(crate::SandboxError::Unavailable { .. })
                ));
            }
            assert!(sandbox.run(&expired, &cmd, &live, None).is_err());
            assert!(sandbox.run(&spec, &late, &live, None).is_err());
            assert!(sandbox.run(&spec, &cmd, &cancel, None).is_err());
            assert_eq!(
                sandbox.run(&spec, &cmd, &live, None).unwrap().stdout.trim(),
                r#""two words""#
            );
        });
        crate::uninstall_windows_shell(&root).unwrap();
        if let Err(error) = result {
            std::panic::resume_unwind(error);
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
    fn printed_letters_survive_whatever_character_set_the_console_uses() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("café £5.txt"), "déjà UTF-8\r\n").unwrap();
        for page in [437, 65001] {
            let line = format!("chcp {page} >nul & dir /b & dir /b 1>&2 & type *.txt 2>nul");
            let cmd = CommandSpec::new("cmd", &["/D", "/C", &line], dir.path());
            let out = Sandbox::detect()
                .run(
                    &SandboxSpec::unsandboxed("owner"),
                    &cmd,
                    &CancelToken::new(),
                    None,
                )
                .unwrap();
            let lines: Vec<_> = out.stdout.lines().collect();
            assert_eq!(lines, ["café £5.txt", "déjà UTF-8"], "{page}");
            assert_eq!(out.stderr.trim(), "café £5.txt", "{page}");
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
        let cmd = CommandSpec::windows_shell(&line, dir.path());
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
        let (child, job) = create_suspended(&command, None, Some(&observation)).unwrap();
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
