//! Follow parentage before signalling the shell. A worker may leave the call's group, and its
//! new group may already contain unrelated processes. Never signal that group by number.

use std::collections::HashSet;
use std::io;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal};

/// Waits for an owned launcher without releasing its PID to the allocator.
pub fn wait(child: &std::process::Child) -> io::Result<()> {
    use rustix::process::{WaitId, WaitIdOptions, waitid};
    waitid(
        WaitId::Pid(valid_pid(child.id())?),
        WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
    )
    .map(|_| ())
    .map_err(Into::into)
}

pub struct ChildIdentity(Option<Worker>);

/// Capture immediately after spawn, before any caller can reap the launcher.
pub fn child_identity(child: &std::process::Child) -> io::Result<ChildIdentity> {
    Worker::open(child.id()).map(ChildIdentity)
}

pub fn stop_child(child: &std::process::Child, original: &ChildIdentity) -> io::Result<bool> {
    let Some(root) = &original.0 else {
        return Ok(false);
    };
    if root.pid() != child.id() || !root.current()? {
        return Ok(false);
    }
    Workers::stop_if(child.id(), || root.current()).finish_tree()
}

/// Observes an exit without releasing the leader's PID before its group is stopped.
pub fn try_wait(child: &mut std::process::Child) -> io::Result<Option<std::process::ExitStatus>> {
    use rustix::process::{WaitId, WaitIdOptions, waitid};
    use std::os::unix::process::ExitStatusExt;
    let status = match waitid(
        WaitId::Pid(valid_pid(child.id())?),
        WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
    ) {
        Ok(status) => status,
        Err(rustix::io::Errno::CHILD) => return child.try_wait(),
        Err(error) => return Err(error.into()),
    };
    status
        .map(|status| {
            let raw = if let Some(code) = status.exit_status() {
                code << 8
            } else if let Some(signal) = status.terminating_signal() {
                signal | if status.dumped() { 128 } else { 0 }
            } else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            Ok(std::process::ExitStatus::from_raw(raw))
        })
        .transpose()
}

/// How long one search may take. 2 s: slugger-mini-ouroboros-3740, 2026-12-30, an estimate: a
/// search takes milliseconds, and only a machine that hardly runs us needs more.
const SEARCH: Duration = Duration::from_secs(2);

pub struct Workers {
    root: u32,
    identity: Option<Worker>,
    /// Everything found so far, a parent before what it started.
    known: Vec<Worker>,
    result: io::Result<()>,
    signalled: bool,
}

impl Workers {
    pub fn stop(root: u32) -> Self {
        Self::stop_with(root, children)
    }

    fn stop_with(root: u32, mut list: impl FnMut(u32, Instant) -> io::Result<Vec<u32>>) -> Self {
        Self::stop_checked(root, || Ok(true), &mut list)
    }

    /// Checks a saved identity after pinning the root, before signalling or following anything.
    pub fn stop_if(root: u32, same: impl FnOnce() -> io::Result<bool>) -> Self {
        Self::stop_checked(root, same, children)
    }

    fn stop_checked(
        root: u32,
        same: impl FnOnce() -> io::Result<bool>,
        mut list: impl FnMut(u32, Instant) -> io::Result<Vec<u32>>,
    ) -> Self {
        let mut workers = Self {
            root,
            identity: None,
            known: Vec::new(),
            result: Ok(()),
            signalled: false,
        };
        match Worker::open(root) {
            Ok(identity) => workers.identity = identity,
            Err(e) => workers.failed(e),
        }
        if workers.identity.is_none() {
            return workers;
        }
        match same().and_then(|same| {
            if same {
                workers.root_current()
            } else {
                Ok(false)
            }
        }) {
            Ok(true) => {}
            other => {
                workers.identity = None;
                workers.failed(other.err().unwrap_or_else(|| {
                    io::Error::other("command identity changed before cleanup")
                }));
                return workers;
            }
        }
        for worker in workers.find(Instant::now() + SEARCH, &mut list) {
            // As for the shell, a refusal matters if the final kill is refused too.
            workers.signalled |= workers.known[worker].signal(Signal::TERM).unwrap_or(false);
        }
        workers
    }

    /// Adds what the shell and the known workers have started, and returns which of it left the
    /// shell's group. One process that can't be read doesn't hide the others.
    fn find(
        &mut self,
        deadline: Instant,
        list: &mut impl FnMut(u32, Instant) -> io::Result<Vec<u32>>,
    ) -> Vec<usize> {
        let mut outside = Vec::new();
        let mut seen = HashSet::from([self.root]);
        for worker in &self.known {
            if worker.current().unwrap_or(true) {
                seen.insert(worker.pid());
            }
        }
        let mut pending: Vec<Option<usize>> = (0..self.known.len()).map(Some).collect();
        pending.push(None);
        while let Some(owner) = pending.pop() {
            let parent = owner.map_or(self.root, |worker| self.known[worker].pid());
            if let Err(e) = check_deadline(deadline) {
                self.failed(e);
                break;
            }
            // Discard the list if its parent changed hands while we were reading it.
            let pids = list(parent, deadline);
            match owner.map_or_else(
                || self.root_current(),
                |worker| self.known[worker].current(),
            ) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    self.failed(e);
                    continue;
                }
            }
            let pids = match pids {
                Ok(pids) => pids,
                Err(e) => {
                    self.failed(e);
                    continue;
                }
            };
            for pid in pids {
                if pid <= 1 || !seen.insert(pid) {
                    continue;
                }
                match Worker::child(pid, parent) {
                    Ok(Some((worker, group))) => {
                        let index = self.known.len();
                        self.known.push(worker);
                        if group != self.root {
                            outside.push(index);
                        }
                        pending.push(Some(index));
                    }
                    Ok(None) => {}
                    Err(e) => self.failed(e),
                }
            }
        }
        outside
    }

    fn failed(&mut self, error: io::Error) {
        if self.result.is_ok() {
            self.result = Err(error);
        }
    }

    /// Ends everything the call started. Call it before the shell's group is killed: a killed
    /// parent no longer leads to what it started.
    pub fn finish(mut self) -> io::Result<()> {
        self.catch_up();
        self.kill().map(|_| ())
    }

    fn root_current(&self) -> io::Result<bool> {
        self.identity.as_ref().map_or(Ok(false), Worker::current)
    }

    /// Ends the original root and group as well as its discovered workers.
    pub fn finish_tree(mut self) -> io::Result<bool> {
        self.catch_up();
        let current = self.root_current();
        let group = match current {
            Ok(true) => signal_group(self.root, Signal::KILL),
            Ok(false) => Ok(false),
            Err(e) => Err(e),
        };
        let root = self
            .identity
            .as_ref()
            .map_or(Ok(false), |worker| worker.signal(Signal::KILL));
        self.kill()
            .and_then(|workers| root.and_then(|root| group.map(|group| workers || root || group)))
    }
}

fn valid_pid(pid: u32) -> io::Result<Pid> {
    if pid <= 1 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Pid::from_raw(i32::try_from(pid).map_err(io::Error::other)?)
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

#[cfg(target_os = "macos")]
fn send(pid: u32, signal: Signal) -> io::Result<bool> {
    match rustix::process::kill_process(valid_pid(pid)?, signal) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn signal_group(pid: u32, signal: Signal) -> io::Result<bool> {
    match rustix::process::kill_process_group(valid_pid(pid)?, signal) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        #[cfg(target_os = "macos")]
        Err(rustix::io::Errno::PERM) if !group_runs(pid) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(target_os = "macos")]
fn group_runs(pid: u32) -> bool {
    list_macos(libproc::processes::ProcFilter::ByProgramGroup { pgrpid: pid }).map_or(
        true,
        |pids| {
            pids.into_iter()
                .any(|pid| inspect(pid).map_or(true, |info| info.is_some_and(|info| !info.zombie)))
        },
    )
}

struct Info {
    #[cfg(target_os = "linux")]
    start: u64,
    #[cfg(target_os = "macos")]
    start: (i64, i32),
    parent: u32,
    group: u32,
    zombie: bool,
}

#[cfg(target_os = "linux")]
fn inspect(pid: u32) -> io::Result<Option<Info>> {
    let stat = match std::fs::read(format!("/proc/{pid}/stat")) {
        Err(e) if gone(&e) => {
            std::fs::metadata("/proc/self/stat")?;
            return Ok(None);
        }
        other => other?,
    };
    let tail = stat.rsplit(|&b| b == b')').next().unwrap_or_default();
    let fields: Vec<_> = std::str::from_utf8(tail)
        .map_err(io::Error::other)?
        .split_ascii_whitespace()
        .collect();
    let field = |at| fields.get(at).ok_or(io::ErrorKind::InvalidData);
    Ok(Some(Info {
        start: field(19)?.parse().map_err(io::Error::other)?,
        parent: field(1)?.parse().map_err(io::Error::other)?,
        group: field(2)?.parse().map_err(io::Error::other)?,
        zombie: *field(0)? == "Z",
    }))
}

#[cfg(target_os = "macos")]
fn inspect(pid: u32) -> io::Result<Option<Info>> {
    let raw = i32::try_from(pid).map_err(io::Error::other)?;
    let pid = valid_pid(pid)?;
    match libproc::proc_pid::kproc_info_raw(raw) {
        Ok(info) => Ok(Some(Info {
            start: (info.kp_proc.p_un.tv_sec, info.kp_proc.p_un.tv_usec),
            parent: u32::try_from(info.kp_eproc.e_ppid).map_err(io::Error::other)?,
            group: u32::try_from(info.kp_eproc.e_pgid).map_err(io::Error::other)?,
            zombie: info.kp_proc.p_stat == 5,
        })),
        Err(message) => match rustix::process::test_kill_process(pid) {
            Err(rustix::io::Errno::SRCH) => Ok(None),
            _ => Err(io::Error::other(message)),
        },
    }
}

impl Workers {
    /// Finds what was started since the first search, such as a shell's next step or its cleanup.
    /// A frozen process starts nothing, so a search that finds nothing new is complete.
    fn catch_up(&mut self) {
        let deadline = Instant::now() + SEARCH;
        // The kill that follows reports what can't be signalled.
        if self.root_current().unwrap_or(false) {
            let _ = signal_group(self.root, Signal::STOP);
            if let Some(root) = &self.identity {
                let _ = root.signal(Signal::STOP);
            }
        }
        let mut frozen = 0;
        loop {
            for worker in &self.known[frozen..] {
                let _ = worker.signal(Signal::STOP);
            }
            frozen = self.known.len();
            self.find(deadline, &mut children);
            if self.known.len() == frozen || Instant::now() >= deadline {
                break;
            }
        }
    }

    fn kill(mut self) -> io::Result<bool> {
        // A parent before what it started, so no shell sees its child killed and writes about it.
        for worker in std::mem::take(&mut self.known) {
            match worker.signal(Signal::KILL) {
                Ok(sent) => self.signalled |= sent,
                // Linux also refuses to signal another user's process that has already ended.
                Err(_)
                    if inspect(worker.pid())
                        .is_ok_and(|found| found.is_none_or(|info| info.zombie)) => {}
                Err(error) => self.failed(error),
            }
        }
        self.result.map(|_| self.signalled)
    }
}

fn check_deadline(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "listing command workers",
        ));
    }
    Ok(())
}

/// Whether this is how `/proc` says that a process has ended, before its file is opened or after.
#[cfg(target_os = "linux")]
fn gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error())
}

#[cfg(target_os = "linux")]
fn children(parent: u32, deadline: Instant) -> io::Result<Vec<u32>> {
    let mut pids = Vec::new();
    let tasks = match std::fs::read_dir(format!("/proc/{parent}/task")) {
        Err(e) if gone(&e) => return Ok(pids),
        other => other?,
    };
    for task in tasks {
        check_deadline(deadline)?;
        let task = match task {
            Err(e) if gone(&e) => break,
            other => other?,
        };
        let list = match std::fs::read_to_string(task.path().join("children")) {
            Err(e) if gone(&e) => continue,
            other => other?,
        };
        for pid in list.split_whitespace() {
            check_deadline(deadline)?;
            pids.push(pid.parse::<u32>().map_err(io::Error::other)?);
        }
    }
    Ok(pids)
}

#[cfg(target_os = "linux")]
struct Worker {
    pid: u32,
    start: u64,
    fd: std::os::fd::OwnedFd,
}

#[cfg(target_os = "linux")]
impl Worker {
    fn child(pid: u32, parent: u32) -> io::Result<Option<(Self, u32)>> {
        let Some(worker) = Self::open(pid)? else {
            return Ok(None);
        };
        Ok(inspect(pid)?
            .filter(|info| info.parent == parent && info.start == worker.start)
            .map(|info| (worker, info.group)))
    }

    fn open(pid: u32) -> io::Result<Option<Self>> {
        let fd = match rustix::process::pidfd_open(
            valid_pid(pid)?,
            rustix::process::PidfdFlags::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::SRCH) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(inspect(pid)?.map(|info| Self {
            pid,
            start: info.start,
            fd,
        }))
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn current(&self) -> io::Result<bool> {
        use std::os::fd::AsRawFd;
        let fd = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", self.fd.as_raw_fd()))?;
        let pinned = fd
            .lines()
            .find_map(|line| line.strip_prefix("Pid:"))
            .is_some_and(|pid| pid.trim().parse::<u32>().ok() == Some(self.pid));
        Ok(pinned && inspect(self.pid)?.is_some_and(|info| info.start == self.start))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::{Command, Stdio};

    fn script(dir: &Path) -> String {
        format!(
            r#"alarm 12; my $pid = fork(); defined($pid) or die $!; if (!$pid) {{ setpgrp(0, 0) or die $!; $SIG{{TERM}} = "IGNORE"; open my $f, ">", "{}" or die $!; print $f "$$\n"; close $f; sleep 12; exit; }} sleep 12;"#,
            dir.join("worker").display()
        )
    }

    fn ready(dir: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Ok(text) = std::fs::read_to_string(dir.join("worker"))
                && let Ok(pid) = text.trim().parse()
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "fixture did not become ready");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn prove(dir: &Path) {
        let pid = ready(dir);
        let deadline = Instant::now() + Duration::from_secs(2);
        while inspect(pid).unwrap().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let survivor = inspect(pid).unwrap().is_some();
        // On a failed proof, wait for the finite fixture; never reopen a PID to retire it.
        let deadline = Instant::now() + Duration::from_secs(14);
        while inspect(pid).unwrap().is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        eprintln!(
            "test-owned worker={pid}, survivor_before_fixture_retirement={survivor}, still_running={}",
            inspect(pid).unwrap().is_some()
        );
        assert!(!survivor, "worker escaped the stop");
    }

    #[test]
    fn escaped_workers_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("/usr/bin/perl");
        cmd.args(["-e", &script(dir.path())])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::hooks::own_process_group(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let identity = crate::hooks::child_identity(&child).unwrap();
        ready(dir.path());
        crate::hooks::stop_process_group(&mut child, &identity);
        prove(dir.path());
    }

    #[test]
    fn escaped_workers_ouro_cli() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("/usr/bin/perl");
        cmd.args(["-e", &script(dir.path())]);
        let deadline = Instant::now() + Duration::from_secs(8);
        let result = crate::ouro_cli::output_until(&mut cmd, &|| {
            dir.path().join("worker").exists() || Instant::now() >= deadline
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        prove(dir.path());
    }

    #[test]
    fn escaped_workers_ouro_cli_keeps_the_launcher_until_the_timeout_decision() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let leader = dir.path().join("leader");
        let mut cmd = Command::new("/usr/bin/perl");
        cmd.args(["-e", "my $pid = fork(); defined($pid) or die $!; if (!$pid) { sleep 1; exit; } open my $f, '>', $ARGV[0] or die $!; print $f \"$$ $pid\\n\"; close $f; exit;"])
            .arg(&leader);
        let retained = AtomicBool::new(false);
        let result = crate::ouro_cli::output_until(&mut cmd, &|| {
            let Ok(pid) = std::fs::read_to_string(&leader) else {
                return false;
            };
            // Let the finite child close the pipes while this timeout decision is in progress.
            std::thread::sleep(Duration::from_secs(2));
            retained.store(
                inspect(pid.split_whitespace().next().unwrap().parse().unwrap())
                    .unwrap()
                    .is_some_and(|info| info.zombie),
                Ordering::SeqCst,
            );
            true
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        let pids: Vec<u32> = std::fs::read_to_string(&leader)
            .unwrap()
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect();
        let deadline = Instant::now() + Duration::from_secs(3);
        while pids.iter().any(|&pid| inspect(pid).unwrap().is_some()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pids.iter().all(|&pid| inspect(pid).unwrap().is_none()));
        eprintln!("test-owned output collector launcher/worker={pids:?}, survivors=[]");
        assert!(
            retained.load(Ordering::SeqCst),
            "output collection released the launcher"
        );
    }

    #[test]
    fn escaped_workers_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new("/usr/bin/perl");
        cmd.args(["-e", &script(dir.path())]);
        let result = crate::macos_keychain::run(cmd, None, Instant::now() + Duration::from_secs(4));
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
        prove(dir.path());
    }

    #[test]
    fn escaped_workers_wait_retains_leader_until_cleanup() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exit 7"]);
        crate::hooks::own_process_group(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let mut original = child_identity(&child).unwrap();
        super::wait(&child).unwrap();
        let retained = super::inspect(child.id()).unwrap().is_some();
        assert_eq!(child.wait().unwrap().code(), Some(7));
        assert!(retained);
        assert!(!super::stop_child(&child, &original).unwrap());
        let mut replacement_cmd = Command::new("/bin/sleep");
        replacement_cmd.arg("12");
        crate::hooks::own_process_group(&mut replacement_cmd);
        let mut replacement = replacement_cmd.spawn().unwrap();
        // Model numeric reuse with an old pinned generation, without changing the OS allocator.
        original.0.as_mut().unwrap().pid = replacement.id();
        let refused = super::stop_child(&replacement, &original).unwrap();
        let untouched = replacement.try_wait().unwrap().is_none();
        replacement.kill().unwrap();
        replacement.wait().unwrap();
        assert!(!refused && untouched);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn escaped_workers_empty_child_list_ignores_stale_errno() {
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("12");
        crate::hooks::own_process_group(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        errno::set_errno(errno::Errno(2));
        let empty = children(child.id(), Instant::now() + SEARCH);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(empty.unwrap().is_empty());
    }

    #[test]
    fn invalid_roots_are_not_signalled() {
        for pid in [0, 1, u32::MAX] {
            assert!(Workers::stop(pid).finish_tree().is_err());
        }
    }

    #[test]
    fn a_refused_saved_identity_leaves_its_process_untouched() {
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("12");
        crate::hooks::own_process_group(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let refused = Workers::stop_if(child.id(), || Ok(false)).finish_tree();
        let untouched = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(refused.is_err() && untouched);
    }
}

#[cfg(target_os = "linux")]
impl Worker {
    fn signal(&self, signal: Signal) -> io::Result<bool> {
        match rustix::process::pidfd_send_signal(&self.fd, signal) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::SRCH) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(target_os = "macos")]
fn children(parent: u32, deadline: Instant) -> io::Result<Vec<u32>> {
    let pids = list_macos(libproc::processes::ProcFilter::ByParentProcess { ppid: parent })?;
    check_deadline(deadline)?;
    Ok(pids)
}

#[cfg(target_os = "macos")]
fn list_macos(filter: libproc::processes::ProcFilter) -> io::Result<Vec<u32>> {
    // libproc checks errno on an empty result without clearing a previous operation's errno.
    errno::set_errno(errno::Errno(0));
    libproc::processes::pids_by_type(filter)
}

#[cfg(target_os = "macos")]
struct Worker {
    pid: u32,
    start: (i64, i32),
}

#[cfg(target_os = "macos")]
impl Worker {
    fn child(pid: u32, parent: u32) -> io::Result<Option<(Self, u32)>> {
        Ok(inspect(pid)?
            .filter(|info| info.parent == parent)
            .map(|info| {
                let start = info.start;
                (Self { pid, start }, info.group)
            }))
    }

    fn open(pid: u32) -> io::Result<Option<Self>> {
        valid_pid(pid)?;
        Ok(inspect(pid)?.map(|info| Self {
            pid,
            start: info.start,
        }))
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn current(&self) -> io::Result<bool> {
        Ok(inspect(self.pid)?.is_some_and(|info| info.start == self.start))
    }

    fn signal(&self, signal: Signal) -> io::Result<bool> {
        if self.current()? {
            return send(self.pid, signal);
        }
        Ok(false)
    }
}

#[cfg(test)]
#[test]
fn partial_discovery_still_stops_the_known_worker() -> io::Result<()> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};

    let mut control = Command::new("/usr/bin/perl")
        .args(["-e", "alarm 12; <STDIN>"])
        .stdin(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let mut worker = Command::new("/usr/bin/perl")
        .args([
            "-e",
            r#"$SIG{TERM} = "IGNORE"; $|=1; print "ready\n"; sleep 6"#,
        ])
        .stdout(Stdio::piped())
        .process_group(control.id() as i32)
        .spawn()?;
    let mut ready = String::new();
    BufReader::new(worker.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?).read_line(&mut ready)?;
    let root = std::process::id();
    let start = Instant::now();
    let workers = Workers::stop_with(root, |parent, _| {
        if parent == root {
            Ok(vec![worker.id()])
        } else {
            assert_eq!(parent, worker.id());
            Err(io::ErrorKind::PermissionDenied.into())
        }
    });
    let result = workers.kill().map_err(|e| e.kind());
    let elapsed = start.elapsed();
    let status = worker.wait()?;
    let unrelated_alive = control.try_wait()?.is_none();
    if unrelated_alive {
        control
            .stdin
            .take()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .write_all(b"\n")?;
    }
    let control_status = control.wait()?;
    assert_eq!(ready, "ready\n");
    eprintln!(
        "discovery={result:?} after {elapsed:?}, worker={status}, unrelated_alive={unrelated_alive}"
    );
    assert_eq!(result, Err(io::ErrorKind::PermissionDenied));
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    assert!(unrelated_alive && control_status.success());
    assert_eq!(
        status.signal(),
        Some(Signal::KILL.as_raw()),
        "known worker escaped cleanup"
    );
    Ok(())
}
