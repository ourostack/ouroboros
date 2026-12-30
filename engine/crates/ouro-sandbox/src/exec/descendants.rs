//! Follow parentage before signalling the shell. A worker may leave the call's group, and its
//! new group may already contain unrelated processes. Never signal that group by number.

use std::collections::HashSet;
use std::io;
use std::rc::Rc;
use std::time::Instant;

use crate::stop::GRACE;

pub(super) struct Workers {
    outside: Vec<Rc<Worker>>,
    result: io::Result<()>,
}

impl Workers {
    pub(super) fn stop(root: u32) -> Self {
        Self::stop_with(root, children)
    }

    fn stop_with(root: u32, list: impl FnMut(u32, Instant) -> io::Result<Vec<u32>>) -> Self {
        let mut workers = Self {
            outside: Vec::new(),
            result: Ok(()),
        };
        workers.result = workers.find(root, list);
        for worker in workers.outside.iter().rev() {
            // As for the shell, a refusal matters if the final kill is refused too.
            let _ = worker.signal(libc::SIGTERM);
        }
        workers
    }

    fn find(
        &mut self,
        root: u32,
        mut list: impl FnMut(u32, Instant) -> io::Result<Vec<u32>>,
    ) -> io::Result<()> {
        let deadline = Instant::now() + GRACE;
        let mut seen = HashSet::from([root]);
        let mut pending = vec![(root, None::<Rc<Worker>>)];
        while let Some((parent, owner)) = pending.pop() {
            check_deadline(deadline)?;
            let pids = list(parent, deadline)?;
            // The shell is still unreaped. For any other parent, discard the list if its
            // pid changed hands while we were reading it.
            if let Some(worker) = owner
                && !worker.current()?
            {
                continue;
            }
            for pid in pids {
                check_deadline(deadline)?;
                if pid <= 1 || !seen.insert(pid) {
                    continue;
                }
                if let Some((worker, group)) = Worker::child(pid, parent)? {
                    let child = Rc::new(worker);
                    // Cleanup owns the identity before another lookup can fail or time out.
                    if group != root {
                        self.outside.push(Rc::clone(&child));
                    }
                    pending.push((pid, Some(child)));
                }
            }
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> io::Result<()> {
        // A parent before what it started, so no shell sees its child killed and writes about it.
        for worker in &self.outside {
            self.result = self.result.and(worker.signal(libc::SIGKILL));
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

#[cfg(target_os = "linux")]
fn children(parent: u32, deadline: Instant) -> io::Result<Vec<u32>> {
    let mut pids = Vec::new();
    let tasks = match std::fs::read_dir(format!("/proc/{parent}/task")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(pids),
        other => other?,
    };
    for task in tasks {
        check_deadline(deadline)?;
        let list = match std::fs::read_to_string(task?.path().join("children")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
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
struct Worker(std::os::fd::OwnedFd);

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
        let worker = Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw as i32) });
        let stat = match std::fs::read(format!("/proc/{pid}/stat")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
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

    fn current(&self) -> io::Result<bool> {
        self.send(0)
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
                self.0.as_raw_fd(),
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
    pid: i32,
    start: (u64, u64),
}

#[cfg(target_os = "macos")]
impl Worker {
    fn info(pid: i32) -> io::Result<Option<libc::proc_bsdinfo>> {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = std::mem::size_of_val(&info) as i32;
        // SAFETY: PROC_PIDTBSDINFO writes this type, read only on a full reply.
        #[allow(unsafe_code)]
        unsafe {
            if libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            ) == size
            {
                return Ok(Some(info.assume_init()));
            }
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        Err(error)
    }

    fn child(pid: u32, parent: u32) -> io::Result<Option<(Self, u32)>> {
        let pid = i32::try_from(pid).map_err(io::Error::other)?;
        let Some(info) = Self::info(pid)?.filter(|info| info.pbi_ppid == parent) else {
            return Ok(None);
        };
        let start = (info.pbi_start_tvsec, info.pbi_start_tvusec);
        Ok(Some((Self { pid, start }, info.pbi_pgid)))
    }

    fn current(&self) -> io::Result<bool> {
        Ok(Self::info(self.pid)?
            .is_some_and(|info| (info.pbi_start_tvsec, info.pbi_start_tvusec) == self.start))
    }

    fn signal(&self, signal: i32) -> io::Result<()> {
        if self.current()? {
            crate::procinfo::send(self.pid, signal)?;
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
    use std::time::Duration;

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
    let result = workers.finish().map_err(|e| e.kind());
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
