//! Follow parentage before signalling the shell. A worker may leave the call's group, and its
//! new group may already contain unrelated processes. Never signal that group by number.

use std::collections::HashSet;
use std::io;
use std::time::{Duration, Instant};

use crate::procinfo;

/// How long one search may take. 2 s: slugger-mini-ouroboros-3740, 2026-12-30, an estimate: a
/// search takes milliseconds, and only a machine that hardly runs us needs more.
const SEARCH: Duration = Duration::from_secs(2);

pub(super) struct Workers {
    root: u32,
    /// Everything found so far, a parent before what it started.
    known: Vec<Worker>,
    result: io::Result<()>,
}

impl Workers {
    pub(super) fn stop(root: u32) -> Self {
        Self::stop_with(root, children)
    }

    fn stop_with(root: u32, mut list: impl FnMut(u32, Instant) -> io::Result<Vec<u32>>) -> Self {
        let mut workers = Self {
            root,
            known: Vec::new(),
            result: Ok(()),
        };
        for worker in workers.find(Instant::now() + SEARCH, &mut list) {
            // As for the shell, a refusal matters if the final kill is refused too.
            let _ = workers.known[worker].signal(libc::SIGTERM);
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
            // The shell is still unreaped. For any other parent, discard the list if its
            // pid changed hands while we were reading it.
            let pids = match list(parent, deadline) {
                Ok(pids) => match owner.map(|worker| self.known[worker].current()) {
                    None | Some(Ok(true)) => pids,
                    Some(Ok(false)) => continue,
                    Some(Err(e)) => {
                        self.failed(e);
                        continue;
                    }
                },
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
    pub(super) fn finish(mut self) -> io::Result<()> {
        self.catch_up();
        self.kill()
    }

    /// Finds what was started since the first search, such as a shell's next step or its cleanup.
    /// A frozen process starts nothing, so a search that finds nothing new is complete.
    fn catch_up(&mut self) {
        let deadline = Instant::now() + SEARCH;
        // The kill that follows reports what can't be signalled.
        let _ = procinfo::signal_group(self.root, libc::SIGSTOP);
        let mut frozen = 0;
        loop {
            for worker in &self.known[frozen..] {
                let _ = worker.signal(libc::SIGSTOP);
            }
            frozen = self.known.len();
            self.find(deadline, &mut children);
            if self.known.len() == frozen || Instant::now() >= deadline {
                break;
            }
        }
    }

    fn kill(mut self) -> io::Result<()> {
        // A parent before what it started, so no shell sees its child killed and writes about it.
        for worker in std::mem::take(&mut self.known) {
            if let Err(e) = worker.signal(libc::SIGKILL)
                // Linux also refuses to signal another user's process that has already ended.
                && !procinfo::inspect(worker.pid())
                    .is_ok_and(|found| found.is_none_or(|info| info.zombie))
            {
                self.failed(e);
            }
        }
        self.result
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
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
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
    fd: std::os::fd::OwnedFd,
}

#[cfg(target_os = "linux")]
impl Worker {
    fn child(pid: u32, parent: u32) -> io::Result<Option<(Self, u32)>> {
        use std::os::fd::FromRawFd;
        // SAFETY: pidfd_open takes a positive pid and zero flags, and returns a new descriptor.
        #[allow(unsafe_code)]
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if raw < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(None);
            }
            return Err(error);
        }
        // SAFETY: this is the only owner of the freshly opened pidfd.
        #[allow(unsafe_code)]
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw as i32) };
        let worker = Self { pid, fd };
        let stat = match std::fs::read(format!("/proc/{pid}/stat")) {
            Err(e) if gone(&e) => return Ok(None),
            other => other?,
        };
        // The name can contain spaces, parentheses and non-UTF-8 bytes.
        let tail = stat.rsplit(|&b| b == b')').next().unwrap_or_default();
        let mut fields = std::str::from_utf8(tail)
            .map_err(io::Error::other)?
            .split_ascii_whitespace()
            .skip(1);
        let mut number = || {
            fields
                .next()
                .and_then(|f| f.parse::<u32>().ok())
                .ok_or(io::ErrorKind::InvalidData)
        };
        Ok((number()? == parent).then_some((worker, number()?)))
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn current(&self) -> io::Result<bool> {
        match self.send(0) {
            // It runs as another user.
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => Ok(true),
            other => other,
        }
    }

    fn signal(&self, signal: i32) -> io::Result<()> {
        self.send(signal).map(|_| ())
    }

    fn send(&self, signal: i32) -> io::Result<bool> {
        use std::os::fd::AsRawFd;
        // SAFETY: the owned pidfd identifies this worker even after reparenting or pid reuse.
        #[allow(unsafe_code)]
        let ret = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if ret < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(false);
            }
            return Err(error);
        }
        Ok(true)
    }
}

#[cfg(target_os = "macos")]
fn children(parent: u32, deadline: Instant) -> io::Result<Vec<u32>> {
    // SAFETY: a null buffer requests the space needed, in pids.
    #[allow(unsafe_code)]
    let count = unsafe { libc::proc_listchildpids(parent as i32, std::ptr::null_mut(), 0) };
    check_deadline(deadline)?;
    let mut pids = vec![0u32; usize::try_from(count).map_err(io::Error::other)?];
    let size = std::mem::size_of_val(pids.as_slice());
    // SAFETY: `pids` has space for exactly `size` bytes. The result counts pids, not bytes.
    #[allow(unsafe_code)]
    let found =
        unsafe { libc::proc_listchildpids(parent as i32, pids.as_mut_ptr().cast(), size as i32) };
    check_deadline(deadline)?;
    pids.truncate(usize::try_from(found).map_err(io::Error::other)?);
    Ok(pids)
}

#[cfg(target_os = "macos")]
struct Worker {
    pid: u32,
    start: [u8; 16],
}

#[cfg(target_os = "macos")]
impl Worker {
    fn child(pid: u32, parent: u32) -> io::Result<Option<(Self, u32)>> {
        Ok(procinfo::kernel_info(pid)?
            .filter(|info| info.parent == parent)
            .map(|info| {
                let start = info.start;
                (Self { pid, start }, info.group)
            }))
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn current(&self) -> io::Result<bool> {
        Ok(procinfo::kernel_info(self.pid)?.is_some_and(|info| info.start == self.start))
    }

    fn signal(&self, signal: i32) -> io::Result<()> {
        if self.current()? {
            procinfo::send(i32::try_from(self.pid).map_err(io::Error::other)?, signal)?;
        }
        Ok(())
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
        Some(libc::SIGKILL),
        "known worker escaped cleanup"
    );
    Ok(())
}
