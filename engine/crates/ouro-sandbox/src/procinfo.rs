//! Process identity helpers: liveness, a start-time token that survives pid reuse, and
//! process-group termination.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    /// Stable for the life of the process; differs for a later process that reuses the pid.
    pub start_token: u64,
    pub zombie: bool,
}

fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(target_os = "linux")]
pub fn inspect(pid: u32) -> Option<ProcInfo> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_linux_stat(&stat)
}

#[cfg(all(unix, not(target_os = "linux")))]
pub fn inspect(pid: u32) -> Option<ProcInfo> {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=,lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    parse_ps(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(windows)]
pub fn inspect(pid: u32) -> Option<ProcInfo> {
    let out = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.contains(&format!("\"{pid}\"")).then_some(ProcInfo {
        start_token: 0,
        zombie: false,
    })
}

/// `/proc/<pid>/stat`: the command name sits in parentheses and may itself contain spaces or
/// parentheses, so fields are counted from the last `)`.
pub fn parse_linux_stat(stat: &str) -> Option<ProcInfo> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let state = fields.first()?;
    let start: u64 = fields.get(19)?.parse().ok()?;
    Some(ProcInfo {
        start_token: start,
        zombie: *state == "Z",
    })
}

pub fn parse_ps(output: &str) -> Option<ProcInfo> {
    let line = output.lines().find(|l| !l.trim().is_empty())?;
    let mut parts = line.split_whitespace();
    let stat = parts.next()?;
    let started = parts.collect::<Vec<_>>().join(" ");
    if started.is_empty() {
        return None;
    }
    Some(ProcInfo {
        start_token: fnv(&started),
        zombie: stat.starts_with('Z'),
    })
}

pub fn is_alive(pid: u32) -> bool {
    inspect(pid).is_some_and(|p| !p.zombie)
}

/// When this machine last started; `None` when this system can't say.
pub fn booted_at() -> Option<std::time::SystemTime> {
    #[cfg(target_os = "linux")]
    let said = std::fs::read_to_string("/proc/stat").ok()?;
    #[cfg(not(target_os = "linux"))]
    let said = {
        let asked = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.boottime"])
            .output()
            .ok()?;
        String::from_utf8_lossy(&asked.stdout).into_owned()
    };
    parse_boot(&said).map(|s| std::time::UNIX_EPOCH + std::time::Duration::from_secs(s))
}

/// The boot second in `/proc/stat` (`btime 1798044900`) or in `sysctl kern.boottime`
/// (`{ sec = 1798044900, usec = 628234 } Wed ...`).
fn parse_boot(said: &str) -> Option<u64> {
    let mut words = said
        .split([' ', '\n', ','])
        .filter(|w| !matches!(*w, "" | "="));
    words.find(|w| matches!(*w, "btime" | "sec"))?;
    words.next()?.parse().ok()
}

/// Whether process `pid` holds a POSIX lock on `byte` of `file`; `None` when this system can't say.
/// Asking takes no lock, but on macOS it opens and closes `file`, which drops any lock this process
/// itself holds on it.
#[cfg(target_os = "macos")]
pub fn holds_lock(file: &std::path::Path, pid: u32, byte: i64) -> Option<bool> {
    use std::os::fd::AsRawFd;
    /// `F_GETLK` for the locks of the one process in `l_pid` (<sys/fcntl.h>). Plain `F_GETLK` names
    /// only the first holder, which hides that another has lost its lock.
    const F_GETLKPID: libc::c_int = 66;
    let file = std::fs::File::open(file).ok()?;
    let mut lock = libc::flock {
        l_start: byte,
        l_len: 1,
        l_pid: i32::try_from(pid).ok()?,
        l_type: libc::F_WRLCK,
        l_whence: libc::SEEK_SET as libc::c_short,
    };
    // SAFETY: `file` is open for the whole call, and `lock` is a live `flock`, the one pointer
    // this command reads and writes.
    #[allow(unsafe_code)]
    let asked = unsafe { libc::fcntl(file.as_raw_fd(), F_GETLKPID, &mut lock) };
    (asked == 0).then_some(lock.l_type != libc::F_UNLCK)
}

#[cfg(target_os = "linux")]
pub fn holds_lock(file: &std::path::Path, pid: u32, byte: i64) -> Option<bool> {
    let identity = || {
        let process = inspect(pid).filter(|p| !p.zombie)?;
        Some((process.start_token, linux_file_id(file)?))
    };
    linux_holds_lock(
        pid,
        byte,
        identity,
        || std::fs::read_to_string("/proc/locks"),
        |target| descriptor_lock(target, pid, byte),
    )
}

#[cfg(target_os = "linux")]
fn linux_file_id(file: &std::path::Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(file).ok()?;
    Some(format!(
        "{:02x}:{:02x}:{}",
        libc::major(meta.dev()),
        libc::minor(meta.dev()),
        meta.ino()
    ))
}

// /proc/locks uses the superblock device, but stat on Btrfs names a subvolume. When they
// disagree, read lock records only for descriptors that stat as this very file. Never open
// the database or its sidecars.
#[cfg(target_os = "linux")]
fn descriptor_lock(target: &str, pid: u32, byte: i64) -> Option<bool> {
    let root = std::path::PathBuf::from(format!("/proc/{pid}"));
    let mut absent = Some(false);
    for entry in std::fs::read_dir(root.join("fd")).ok()? {
        let entry = entry.ok()?;
        let path = entry.path();
        let Some(id) = linux_file_id(&path) else {
            absent = None;
            continue;
        };
        if id != target {
            continue;
        }
        let info = std::fs::read_to_string(root.join("fdinfo").join(entry.file_name())).ok()?;
        if linux_file_id(&path)? != target {
            return None;
        }
        if descriptor_holds_byte(&info, target, pid, byte)? {
            return Some(true);
        }
    }
    absent
}

#[cfg(any(target_os = "linux", test))]
fn descriptor_holds_byte(info: &str, file: &str, pid: u32, byte: i64) -> Option<bool> {
    // Older kernels report the lock but omit ino. Never count an empty or stale record.
    match info.lines().find_map(|line| line.strip_prefix("ino:")) {
        Some(ino) if ino.trim() != file.rsplit_once(':')?.1 => return None,
        None if !info.starts_with("pos:") => return None,
        _ => {}
    }
    Some(
        info.lines()
            .filter_map(|line| line.strip_prefix("lock:"))
            .any(|line| lock_place(line, file, pid, byte).is_some()),
    )
}

#[cfg(any(target_os = "linux", test))]
fn linux_holds_lock(
    pid: u32,
    byte: i64,
    mut identity: impl FnMut() -> Option<(u64, String)>,
    mut read: impl FnMut() -> std::io::Result<String>,
    confirm: impl FnOnce(&str) -> Option<bool>,
) -> Option<bool> {
    let (start, file) = identity()?;
    let mut ambiguous = false;
    let mut scan = || {
        let locks = read().ok()?;
        for place in locks
            .lines()
            .filter_map(|l| lock_place(l, &file, pid, byte))
        {
            if place == file {
                return Some(true);
            }
            ambiguous = true;
        }
        Some(false)
    };
    // /proc/locks resumes by position between reads. If an earlier entry disappears, the
    // next read can skip our lock. Confirm a miss from the beginning, for the same process
    // and file; a reused pid or replaced -shm tells us nothing about the original lock.
    let held = scan()? || scan()? || (ambiguous && confirm(&file)?);
    (identity()? == (start, file)).then_some(held)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn holds_lock(_: &std::path::Path, _: u32, _: i64) -> Option<bool> {
    None
}

/// Device and inode of a granted POSIX lock for this pid, inode and byte. A waiting
/// lock's line has `->` after its number.
#[cfg(any(target_os = "linux", test))]
fn lock_place<'a>(line: &'a str, file: &str, pid: u32, byte: i64) -> Option<&'a str> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [_, "POSIX", _, "READ" | "WRITE", holder, place, first, last] = fields[..] else {
        return None;
    };
    (holder.parse() == Ok(pid)
        && place.rsplit_once(':')?.1 == file.rsplit_once(':')?.1
        && first.parse().is_ok_and(|first: i64| first <= byte)
        && (last == "EOF" || last.parse().is_ok_and(|last: i64| byte <= last)))
    .then_some(place)
}

/// Whether `child` has ended, without reaping it: until it is reaped its pid, which is also its
/// group's id, can't be given to another process.
#[cfg(unix)]
pub(crate) fn exited(child: &mut std::process::Child) -> std::io::Result<bool> {
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    // SAFETY: `waitid` writes only the `siginfo_t` it is given, which is plain C data that may be
    // all zeroes and stays so while the child runs.
    #[allow(unsafe_code)]
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        if libc::waitid(libc::P_PID, child.id(), &mut info, flags) == 0 {
            // macOS also answers for a child that is only stopped, though it isn't asked to.
            return Ok(info.si_pid() != 0 && info.si_code != libc::CLD_STOPPED);
        }
    }
    Err(std::io::Error::last_os_error())
}

/// Sends `signal` to the process group made for `pid`, and to `pid` itself, which may have moved to
/// another group. Having nothing left to signal is fine.
#[cfg(unix)]
pub(crate) fn signal_group(pid: u32, signal: i32) -> std::io::Result<()> {
    let Ok(pid @ 2..) = i32::try_from(pid) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    let group = send(-pid, signal);
    // Twice would tell a command that is cleaning up to hurry; twice is harmless when it kills.
    // SAFETY: `getpgid` takes and returns plain integers.
    #[allow(unsafe_code)]
    let moved = unsafe { libc::getpgid(pid) } != pid;
    let itself = if moved || signal == libc::SIGKILL {
        send(pid, signal)
    } else {
        Ok(())
    };
    group.and(itself)
}

/// Signals the process `to`, or the group `-to` when it is negative.
#[cfg(unix)]
fn send(to: i32, signal: i32) -> std::io::Result<()> {
    // SAFETY: `kill` takes plain integers and no pointers, and the one caller passes neither 0,
    // 1 nor -1, so this can never signal every process.
    #[allow(unsafe_code)]
    if unsafe { libc::kill(to, signal) } == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ESRCH) => Ok(()),
        // macOS also says this of a group whose processes have all ended but aren't reaped.
        #[cfg(target_os = "macos")]
        Some(libc::EPERM) if to < 0 && !group_runs(-to) => Ok(()),
        _ => Err(e),
    }
}

/// Whether any process of the group still runs, whoever owns it.
#[cfg(target_os = "macos")]
fn group_runs(group: i32) -> bool {
    /// `PROC_PIDT_SHORTBSDINFO` (<sys/proc_info.h>): answers for any user's process, and for none
    /// that has ended.
    const SHORT_INFO: libc::c_int = 13;
    let mut pids = [0 as libc::pid_t; 1024];
    let mut info = [0u8; 64];
    // SAFETY: each call writes at most the size it is given of the live buffer it points to.
    #[allow(unsafe_code)]
    unsafe {
        let size = std::mem::size_of_val(&pids) as libc::c_int;
        let found = libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), size);
        let Ok(found) = usize::try_from(found) else {
            return true;
        };
        pids.iter().take(found).any(|pid| {
            let buffer = info.as_mut_ptr().cast();
            libc::proc_pidinfo(*pid, SHORT_INFO, 0, buffer, info.len() as libc::c_int) > 0
        })
    }
}

#[cfg(unix)]
pub fn kill_group(pid: u32) {
    let _ = signal_group(pid, libc::SIGKILL);
}

/// Freezes the group `pid` leads and every group its descendants run in, as `timeout` gives its
/// command one. Returns the groups, for [`thaw`].
#[cfg(unix)]
pub(crate) fn freeze(pid: u32) -> Vec<u32> {
    let mut frozen = vec![pid];
    let _ = signal_group(pid, libc::SIGSTOP);
    // One that hadn't stopped yet may have started another since it was listed.
    loop {
        let mut more = groups_under(&processes(), &frozen, std::process::id());
        more.retain(|group| !frozen.contains(group));
        if more.is_empty() {
            return frozen;
        }
        for group in &more {
            let _ = signal_group(*group, libc::SIGSTOP);
        }
        frozen.append(&mut more);
    }
}

/// Lets the groups [`freeze`] returned go on.
#[cfg(unix)]
pub(crate) fn thaw(frozen: &[u32]) {
    for group in frozen.iter().rev() {
        let _ = signal_group(*group, libc::SIGCONT);
    }
}

/// Every process here as its pid, its parent's and its group.
#[cfg(target_os = "linux")]
fn processes() -> Vec<[u32; 3]> {
    let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    all.filter_map(|entry| {
        let pid = entry.file_name().to_str()?.parse().ok()?;
        let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
        // The name before them is in brackets and may hold anything.
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(1);
        let mut next = || fields.next()?.parse().ok();
        Some([pid, next()?, next()?])
    })
    .collect()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn processes() -> Vec<[u32; 3]> {
    let out = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid="])
        .output();
    let text = out.map_or_else(|_| Vec::new(), |out| out.stdout);
    let text = String::from_utf8_lossy(&text);
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let mut next = || fields.next()?.parse().ok();
            Some([next()?, next()?, next()?])
        })
        .collect()
}

/// The groups of `all` that hold a process of `groups` or a descendant of one, but never the
/// group `me` is in.
#[cfg(unix)]
fn groups_under(all: &[[u32; 3]], groups: &[u32], me: u32) -> Vec<u32> {
    let mine = all.iter().find(|p| p[0] == me).map(|p| p[2]);
    let mut under: Vec<[u32; 3]> = Vec::new();
    let mut found = groups.to_vec();
    loop {
        let more: Vec<_> = (all.iter())
            .filter(|p| !under.contains(p) && Some(p[2]) != mine)
            .filter(|p| found.contains(&p[2]) || under.iter().any(|up| up[0] == p[1]))
            .copied()
            .collect();
        if more.is_empty() {
            return found;
        }
        for process in more {
            if !found.contains(&process[2]) {
                found.push(process[2]);
            }
            under.push(process);
        }
    }
}

#[cfg(windows)]
pub fn kill_group(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_boot_time_is_read_on_each_system() {
        let mac = "{ sec = 1798044900, usec = 628234 } Wed Dec 23 08:55:00 2026\n";
        assert_eq!(parse_boot(mac), Some(1_798_044_900));
        let linux = "cpu 1 2 3\nctxt 99\nbtime 1798044900\nprocesses 7\n";
        assert_eq!(parse_boot(linux), Some(1_798_044_900));
        assert_eq!(parse_boot(""), None);
        #[cfg(unix)]
        assert!(booted_at().unwrap() < std::time::SystemTime::now());
    }

    #[cfg(unix)]
    #[test]
    fn a_command_is_held_with_the_groups_under_it_and_nothing_else() {
        // The daemon (10) runs a shell (20) whose `timeout` (21) has a group of its own, with a
        // command in it (22) and one whose parent is gone (23). 30 is another command.
        let all = [
            [10, 1, 10],
            [20, 10, 20],
            [21, 20, 21],
            [22, 21, 21],
            [23, 1, 21],
            [24, 23, 24],
            [25, 20, 10],
            [30, 10, 30],
        ];
        assert_eq!(groups_under(&all, &[20], 10), [20, 21, 24]);
    }

    const SHM: &str = "08:01:131";
    const HELD: &str = "1: POSIX ADVISORY READ 7625 08:01:131 128 128\n";
    const OTHER: &str = "1: POSIX ADVISORY READ 7660 08:01:131 128 128\n";

    fn probe(scans: &[&str]) -> Option<bool> {
        probe_with_descriptor(scans, None)
    }

    fn probe_with_descriptor(scans: &[&str], info: Option<&str>) -> Option<bool> {
        let mut scans = scans.iter();
        linux_holds_lock(
            7625,
            128,
            || Some((42, SHM.to_owned())),
            || match scans.next() {
                Some(text) => Ok(text.to_string()),
                None => Err(std::io::ErrorKind::PermissionDenied.into()),
            },
            |target| descriptor_holds_byte(info?, target, 7625, 128),
        )
    }

    #[test]
    fn a_missed_lock_in_one_listing_does_not_tell_doctor_to_restart() {
        assert_eq!(probe(&[OTHER, HELD]), Some(true));
        assert_eq!(probe(&[HELD]), Some(true));
        assert_eq!(probe(&[OTHER, OTHER]), Some(false));
        assert_eq!(probe(&["", ""]), Some(false));
    }

    #[test]
    fn a_failed_lock_read_is_not_evidence_of_loss() {
        assert_eq!(probe(&[]), None);
        assert_eq!(probe(&[OTHER]), None);
    }

    #[test]
    fn a_different_lock_device_needs_confirmation_from_the_open_file() {
        let superblock = "1: POSIX ADVISORY READ 7625 00:2c:131 128 128\n";
        let scans = [superblock, superblock];
        assert_eq!(probe(&scans), None);
        let held = format!("ino:\t131\nlock:\t{superblock}");
        assert_eq!(probe_with_descriptor(&scans, Some(&held)), Some(true));
        let older = format!("pos:\t0\nlock:\t{superblock}");
        assert_eq!(probe_with_descriptor(&scans, Some(&older)), Some(true));
        assert_eq!(
            probe_with_descriptor(&scans, Some("ino:\t131\n")),
            Some(false)
        );
        assert_eq!(probe_with_descriptor(&scans, Some("ino:\t132\n")), None);
        assert_eq!(probe_with_descriptor(&scans, Some("")), None);
        assert_eq!(probe(&[superblock, HELD]), Some(true));
    }

    #[test]
    fn a_lock_observation_cannot_span_a_restart_or_file_replacement() {
        for listing in [HELD, OTHER] {
            for after in [
                None,
                Some((43, SHM.to_owned())),
                Some((42, "08:01:132".to_owned())),
            ] {
                let mut ids = [Some((42, SHM.to_owned())), after].into_iter();
                let held = linux_holds_lock(
                    7625,
                    128,
                    || ids.next().flatten(),
                    || Ok(listing.to_owned()),
                    |_| None,
                );
                assert_eq!(held, None);
            }
        }
    }

    #[test]
    fn a_proc_locks_line_counts_only_for_its_own_process_file_and_bytes() {
        let held = "3: POSIX  ADVISORY  READ 4242 08:01:131 128 128";
        assert_eq!(lock_place(held, SHM, 4242, 128), Some(SHM));
        assert_eq!(lock_place(held, SHM, 4243, 128), None, "another process");
        assert_eq!(
            lock_place(held, "08:01:132", 4242, 128),
            None,
            "another file"
        );
        assert_eq!(lock_place(held, SHM, 4242, 127), None, "another byte");
        assert_eq!(lock_place(held, SHM, 4242, 129), None, "past the last byte");
        let whole = "4: POSIX  ADVISORY  WRITE 4242 08:01:131 0 EOF";
        assert_eq!(lock_place(whole, SHM, 4242, 128), Some(SHM));
        let waiting = "3: -> POSIX  ADVISORY  READ 4242 08:01:131 128 128";
        assert_eq!(lock_place(waiting, SHM, 4242, 128), None);
        let flock = "5: FLOCK  ADVISORY  WRITE 4242 08:01:131 0 EOF";
        assert_eq!(lock_place(flock, SHM, 4242, 128), None);
    }
}
