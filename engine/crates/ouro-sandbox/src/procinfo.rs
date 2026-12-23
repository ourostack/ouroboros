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
    use std::os::unix::fs::MetadataExt;
    let inode = std::fs::metadata(file).ok()?.ino();
    let locks = std::fs::read_to_string("/proc/locks").ok()?;
    Some(locks.lines().any(|l| locks_byte(l, inode, pid, byte)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn holds_lock(_: &std::path::Path, _: u32, _: i64) -> Option<bool> {
    None
}

/// A `/proc/locks` line, as in `1: POSIX  ADVISORY  READ 4242 08:01:131 128 128`: pid, then
/// device and inode, then first and last byte. A waiting lock's line has `->` after its number.
#[cfg(any(target_os = "linux", test))]
fn locks_byte(line: &str, inode: u64, pid: u32, byte: i64) -> bool {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [_, "POSIX", _, _, holder, place, first, last] = fields[..] else {
        return false;
    };
    holder.parse() == Ok(pid)
        && place.rsplit(':').next().and_then(|i| i.parse().ok()) == Some(inode)
        && first.parse().is_ok_and(|first: i64| first <= byte)
        && (last == "EOF" || last.parse().is_ok_and(|last: i64| byte <= last))
}

#[cfg(unix)]
pub fn kill_group(pid: u32) {
    let Ok(pid) = i32::try_from(pid) else { return };
    if pid <= 1 {
        return;
    }
    // SAFETY: `kill` takes plain integers and no pointers; a negative pid signals the process
    // group, and pid <= 1 is excluded above so this can never signal every process.
    #[allow(unsafe_code)]
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
        libc::kill(pid, libc::SIGKILL);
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
    use super::locks_byte;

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

    #[test]
    fn a_proc_locks_line_counts_only_for_its_own_process_file_and_bytes() {
        let held = "3: POSIX  ADVISORY  READ 4242 08:01:131 128 128";
        assert!(locks_byte(held, 131, 4242, 128));
        assert!(!locks_byte(held, 131, 4243, 128), "another process");
        assert!(!locks_byte(held, 132, 4242, 128), "another file");
        assert!(!locks_byte(held, 131, 4242, 127), "another byte");
        let whole = "4: POSIX  ADVISORY  WRITE 4242 08:01:131 0 EOF";
        assert!(locks_byte(whole, 131, 4242, 128));
        let waiting = "3: -> POSIX  ADVISORY  READ 4242 08:01:131 128 128";
        assert!(!locks_byte(waiting, 131, 4242, 128));
        let flock = "5: FLOCK  ADVISORY  WRITE 4242 08:01:131 0 EOF";
        assert!(!locks_byte(flock, 131, 4242, 128));
    }
}
