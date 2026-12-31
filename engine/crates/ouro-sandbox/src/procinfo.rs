//! Process identity helpers: liveness, a start-time token that survives pid reuse, and
//! process-group termination.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    /// Stable for the life of the process; differs for a later process that reuses the pid.
    pub start_token: u64,
    pub zombie: bool,
    /// macOS kernel start time, in Unix microseconds, not formatted local time.
    pub start_unix_us: Option<u64>,
}

/// How close together a process's start and a time written down may be before the clock could have
/// put them in the wrong order.
// 60s: agent slugger-mini 2026-12-31, ouroboros#4820, Slugger there: treat a close call as unknown
// (issuecomment-8176043302); a clock is put right by seconds, a reused pid is hours later; guess
const CLOSE_CALL_US: u64 = 60_000_000;

impl ProcInfo {
    /// Whether this is the process that had the pid at `written_us`, when something about it was
    /// written down. No two processes have a pid at once, so one that started before then is that
    /// process, and one that started after is another. `None` when that is a close call, when it
    /// started so long before that a clock may have changed, or when its start isn't known.
    pub fn matches_written(&self, written_us: u64) -> Option<bool> {
        let start = self.started_us()?;
        if start > written_us {
            return (start - written_us > CLOSE_CALL_US).then_some(false);
        }
        (written_us - start <= CLOSE_CALL_US).then_some(true)
    }

    /// When it started, in Unix microseconds, by the machine's clock as it is now.
    fn started_us(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        if self.start_unix_us.is_none() {
            // Linux says how many ticks after the machine did.
            // SAFETY: `sysconf` takes and returns plain integers.
            #[allow(unsafe_code)]
            let ticks = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
            let after = self
                .start_token
                .checked_mul(1_000_000)?
                .checked_div(ticks)?;
            return boot_second()?.checked_mul(1_000_000)?.checked_add(after);
        }
        self.start_unix_us
    }

    /// `None` means the saved evidence cannot establish ownership, not that it changed.
    pub fn matches_start(&self, saved: u64, native: Option<u64>, mask: u64) -> Option<bool> {
        if let Some(native) = native {
            return self.start_unix_us.map(|live| native == live);
        }
        // A legacy Mac hash lost its time zone and locale. Even equality can hide pid reuse.
        if cfg!(target_os = "macos") || saved == 0 || self.start_token == 0 {
            None
        } else {
            Some(saved == self.start_token & mask)
        }
    }

    /// Legacy tokens are left unknown for old readers too, rather than looking like pid reuse.
    pub fn saved_token(&self) -> u64 {
        if self.start_unix_us.is_some() {
            0
        } else {
            self.start_token
        }
    }
}

fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The process with this pid, or `None` when there is none. An error means the look itself failed,
/// which says nothing about the process.
#[cfg(target_os = "linux")]
pub fn inspect(pid: u32) -> std::io::Result<Option<ProcInfo>> {
    // It holds the program's name, which needn't be UTF-8.
    match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(stat) => parse_linux_stat(&String::from_utf8_lossy(&stat))
            .map(Some)
            .ok_or_else(|| std::io::ErrorKind::InvalidData.into()),
        // Without /proc no process has a file there.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::metadata("/proc/self/stat").map(|_| None)
        }
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The process with this pid, or `None` when there is none. An error means the look itself failed,
/// which says nothing about the process.
#[cfg(target_os = "macos")]
pub fn inspect(pid: u32) -> std::io::Result<Option<ProcInfo>> {
    let Some(info) = kernel_info(pid)? else {
        return Ok(None);
    };
    let [a, b, c, d, e, f, g, h, i, j, k, l, ..] = info.start;
    let seconds = u64::from_ne_bytes([a, b, c, d, e, f, g, h]);
    let micros = u32::from_ne_bytes([i, j, k, l]);
    Ok(Some(ProcInfo {
        start_token: seconds.checked_mul(1_000_000)
            .and_then(|s| s.checked_add(u64::from(micros)))
            .filter(|_| micros < 1_000_000)
            .ok_or(std::io::ErrorKind::InvalidData)?,
        zombie: info.zombie,
        start_unix_us: seconds.checked_mul(1_000_000)
            .and_then(|s| s.checked_add(u64::from(micros))),
    }))
}

/// `inspect` with a token that every process gets the same. On macOS the one from `inspect` also
/// depends on the locale and time zone of whoever asks, and on Windows it says nothing.
pub fn inspect_exactly(pid: u32) -> std::io::Result<Option<ProcInfo>> {
    #[cfg(target_os = "macos")]
    return Ok(kernel_info(pid)?.map(|info| {
        let [a, b, c, d, e, f, g, h, i, j, k, l, ..] = info.start;
        let seconds = u64::from_ne_bytes([a, b, c, d, e, f, g, h]);
        let micros = u32::from_ne_bytes([i, j, k, l]);
        ProcInfo {
            start_token: seconds.wrapping_mul(1_000_000).wrapping_add(micros.into()),
            zombie: info.zombie,
            start_unix_us: Some(seconds.wrapping_mul(1_000_000).wrapping_add(micros.into())),
        }
    }));
    #[cfg(windows)]
    return crate::inspect_job_process(pid);
    #[cfg(not(any(target_os = "macos", windows)))]
    inspect(pid)
}

#[cfg(target_os = "macos")]
pub(crate) struct KernelInfo {
    /// The start time as the kernel keeps it: seconds, then microseconds.
    pub start: [u8; 16],
    pub zombie: bool,
    pub parent: u32,
    pub group: u32,
}

/// Asks the kernel what `ps` asks it, so it needs no new process and answers for every user's
/// processes. `proc_pidinfo` refuses for those that run as another user, such as `top`.
#[cfg(target_os = "macos")]
pub(crate) fn kernel_info(pid: u32) -> std::io::Result<Option<KernelInfo>> {
    /// `struct kinfo_proc` (<sys/sysctl.h>), which starts with the start time.
    const SIZE: usize = 648;
    const STATE: usize = 36;
    const PARENT: usize = 560;
    const GROUP: usize = 564;
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return Ok(None);
    };
    let mut query = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut found = [0u8; SIZE];
    let mut len = SIZE;
    // SAFETY: the kernel reads the four live integers of `query` and writes at most `len` bytes
    // of the live buffer `found`; nothing is set.
    #[allow(unsafe_code)]
    let asked = unsafe {
        libc::sysctl(
            query.as_mut_ptr(),
            4,
            found.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if asked != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let number = |at: usize| found[at..].first_chunk().map(|b| u32::from_ne_bytes(*b));
    match (len, found.first_chunk(), number(PARENT), number(GROUP)) {
        (0, ..) => Ok(None),
        (SIZE, Some(start), Some(parent), Some(group)) => Ok(Some(KernelInfo {
            start: *start,
            zombie: u32::from(found[STATE]) == libc::SZOMB,
            parent,
            group,
        })),
        _ => Err(std::io::ErrorKind::InvalidData.into()),
    }
}

/// Reads only whether the last argument names this job's exit file. Arguments never leave this
/// function, and a second native inspection rejects a pid changed during the read.
#[cfg(target_os = "macos")]
pub fn job_argument_matches(
    pid: u32,
    seen: &ProcInfo,
    exit: &std::path::Path,
) -> std::io::Result<Option<bool>> {
    use std::os::unix::ffi::OsStrExt;
    let pid_arg = libc::pid_t::try_from(pid).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    let mut query = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let mut argmax: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&argmax);
    // SAFETY: sysctl writes at most `size` into the live integer, reading the two query integers.
    #[allow(unsafe_code)]
    let asked = unsafe {
        libc::sysctl(
            query.as_mut_ptr(),
            2,
            (&mut argmax as *mut libc::c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if asked != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if size != std::mem::size_of_val(&argmax) || argmax <= 0 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut args = vec![0u8; argmax as usize];
    let mut size = args.len();
    let mut query = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid_arg];
    // SAFETY: the query and buffer are live; sysctl writes no more than the given buffer size.
    #[allow(unsafe_code)]
    let asked = unsafe {
        libc::sysctl(
            query.as_mut_ptr(),
            3,
            args.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if asked != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let matches = last_mac_argument(args.get(..size).ok_or(std::io::ErrorKind::InvalidData)?)
        .ok_or(std::io::ErrorKind::InvalidData)?
        == exit.as_os_str().as_bytes();
    let after = inspect(pid)?;
    if seen.start_unix_us.is_none() || after.as_ref() != Some(seen) {
        return Ok(None);
    }
    Ok(Some(matches))
}

#[cfg(not(target_os = "macos"))]
pub fn job_argument_matches(
    _pid: u32,
    _seen: &ProcInfo,
    _exit: &std::path::Path,
) -> std::io::Result<Option<bool>> {
    Ok(None)
}

#[cfg(any(target_os = "macos", test))]
fn last_mac_argument(bytes: &[u8]) -> Option<&[u8]> {
    let argc = i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?);
    if argc <= 0 {
        return None;
    }
    let mut rest = bytes.get(4..)?;
    rest = rest.get(rest.iter().position(|b| *b == 0)? + 1..)?;
    rest = rest.get(rest.iter().position(|b| *b != 0)?..)?;
    let mut last = None;
    for _ in 0..argc {
        let end = rest.iter().position(|b| *b == 0)?;
        last = Some(&rest[..end]);
        rest = rest.get(end + 1..)?;
    }
    last
}

/// [`inspect`], with a token that another process reads the same even in another time zone or
/// locale. [`inspect`]'s own can't change, because older versions saved it.
#[cfg(target_os = "macos")]
pub(crate) fn inspect_for_others(pid: u32) -> std::io::Result<Option<ProcInfo>> {
    Ok(kernel_info(pid)?.map(|info| {
        let [a, b, c, d, e, f, g, h, i, j, k, l, ..] = info.start;
        let seconds = u64::from_ne_bytes([a, b, c, d, e, f, g, h]);
        let micros = u64::from(u32::from_ne_bytes([i, j, k, l]));
        ProcInfo {
            start_token: seconds.wrapping_mul(1_000_000).wrapping_add(micros),
            zombie: info.zombie,
            start_unix_us: Some(seconds.wrapping_mul(1_000_000).wrapping_add(micros)),
        }
    }))
}

#[cfg(not(target_os = "macos"))]
pub(crate) use inspect as inspect_for_others;

/// The process with this pid, or `None` when there is none. An error means the look itself failed,
/// which says nothing about the process.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub fn inspect(pid: u32) -> std::io::Result<Option<ProcInfo>> {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=,lstart=", "-p", &pid.to_string()])
        .output()?;
    Ok(parse_ps(&String::from_utf8_lossy(&out.stdout)))
}

/// The process with this pid, or `None` when there is none. An error means the look itself failed,
/// which says nothing about the process.
#[cfg(windows)]
pub fn inspect(pid: u32) -> std::io::Result<Option<ProcInfo>> {
    use crate::winfile::{WindowsProcess, windows_process};
    // Windows hands out multiples of four, and would open the process at the one below.
    if !pid.is_multiple_of(4) {
        return Ok(None);
    }
    match windows_process(pid) {
        WindowsProcess::Running => Ok(Some(ProcInfo {
            start_token: 0,
            zombie: false,
            start_unix_us: None,
        })),
        WindowsProcess::Gone => Ok(None),
        WindowsProcess::Unknown => Err(std::io::Error::other("Windows couldn't say")),
    }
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
        // `X` is one being reaped this moment.
        zombie: matches!(*state, "Z" | "X"),
        start_unix_us: None,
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
        start_unix_us: None,
    })
}

/// Whether `pid` still runs. One that couldn't be looked at counts as running.
pub fn is_alive(pid: u32) -> bool {
    inspect(pid).map_or(true, |found| found.is_some_and(|p| !p.zombie))
}

/// When this machine last started; `None` when this system can't say.
pub fn booted_at() -> Option<std::time::SystemTime> {
    boot_second().map(|s| std::time::UNIX_EPOCH + std::time::Duration::from_secs(s))
}

/// Names this start of the machine, which a change of its clock leaves as it is; `None` when this
/// system can't say.
#[cfg(target_os = "macos")]
pub fn boot_session_id() -> Option<String> {
    let mut bytes = [0u8; 37];
    let mut len = bytes.len();
    // SAFETY: the name is NUL-terminated and the kernel writes at most `len` live bytes.
    #[allow(unsafe_code)]
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || len != bytes.len() || bytes[36] != 0 {
        return None;
    }
    String::from_utf8(bytes[..36].to_vec()).ok()
}

#[cfg(target_os = "linux")]
pub fn boot_session_id() -> Option<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(id.trim().to_string())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn boot_session_id() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn boot_second() -> Option<u64> {
    parse_boot(&std::fs::read_to_string("/proc/stat").ok()?)
}

/// Asked of the kernel, never of the `sysctl` command: macOS can't make a pipe that no other new
/// process inherits, so reading a command's output can wait on an unrelated process.
#[cfg(target_os = "macos")]
fn boot_second() -> Option<u64> {
    let mut name = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    let mut at = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let size = std::mem::size_of_val(&at);
    let mut len = size;
    // SAFETY: every pointer is to a live value and `len` is the size of `at`.
    #[allow(unsafe_code)]
    let asked = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            2,
            (&raw mut at).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if asked != 0 || len != size {
        return None;
    }
    u64::try_from(at.tv_sec).ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn boot_second() -> Option<u64> {
    None
}

/// The boot second in `/proc/stat` (`btime 1798044900`).
#[cfg(any(target_os = "linux", test))]
fn parse_boot(stat: &str) -> Option<u64> {
    let mut words = stat.split_whitespace();
    words.find(|w| *w == "btime")?;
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
        let process = inspect(pid).ok()?.filter(|p| !p.zombie)?;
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
    signal_group_by(pid, signal, send).map(|_| ())
}

#[cfg(unix)]
fn signal_group_by(
    pid: u32,
    signal: i32,
    send: impl Fn(i32, i32) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    let Ok(pid @ 2..) = i32::try_from(pid) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    if signal == libc::SIGKILL {
        // The group is signalled one process after another. Frozen first, no shell in it can see
        // its child killed and write `Killed: 9` in the command's output before its own turn.
        let _ = send(-pid, libc::SIGSTOP);
    }
    let group = send(-pid, signal);
    // Twice would tell a command that is cleaning up to hurry; twice is harmless when it kills.
    // SAFETY: `getpgid` takes and returns plain integers.
    #[allow(unsafe_code)]
    let moved = unsafe { libc::getpgid(pid) } != pid;
    let itself = if moved || signal == libc::SIGKILL {
        send(pid, signal)
    } else {
        Ok(false)
    };
    let group = group?;
    Ok(itself? || group)
}

/// Whether the process group made for `pid` still has anyone in it.
#[cfg(unix)]
pub(crate) fn group_left(pid: u32) -> bool {
    let Ok(pid @ 2..) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: `kill` takes plain integers, and signal 0 only asks.
    #[allow(unsafe_code)]
    let there = unsafe { libc::kill(-pid, 0) } == 0;
    there || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Signals the process `to`, or the group `-to` when it is negative.
#[cfg(unix)]
pub(crate) fn send(to: i32, signal: i32) -> std::io::Result<bool> {
    // SAFETY: `kill` takes plain integers and no pointers, and the callers pass neither 0,
    // 1 nor -1, so this can never signal every process.
    #[allow(unsafe_code)]
    if unsafe { libc::kill(to, signal) } == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        // macOS also says this of a group whose processes have all ended but aren't reaped.
        #[cfg(target_os = "macos")]
        Some(libc::EPERM) if to < 0 && !group_runs(-to) => Ok(false),
        _ => Err(e),
    }
}

/// A process as its pid, its parent's and its group, whoever owns it; `None` once it has ended.
#[cfg(target_os = "macos")]
fn process(pid: libc::pid_t) -> Option<[u32; 3]> {
    /// `PROC_PIDT_SHORTBSDINFO` (<sys/proc_info.h>), whose 64 bytes start with those three.
    const SHORT_INFO: libc::c_int = 13;
    let mut info = [0u32; 16];
    let size = std::mem::size_of_val(&info) as libc::c_int;
    // SAFETY: the call writes at most `size` bytes of the live buffer `info`.
    #[allow(unsafe_code)]
    let written = unsafe { libc::proc_pidinfo(pid, SHORT_INFO, 0, info.as_mut_ptr().cast(), size) };
    (written > 0).then_some([info[0], info[1], info[2]])
}

/// Whether any process of the group still runs, whoever owns it.
#[cfg(target_os = "macos")]
fn group_runs(group: i32) -> bool {
    let mut pids = [0 as libc::pid_t; 1024];
    let size = std::mem::size_of_val(&pids) as libc::c_int;
    // SAFETY: the call writes at most `size` bytes of the live buffer `pids`.
    #[allow(unsafe_code)]
    let found = unsafe { libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), size) };
    let Ok(found) = usize::try_from(found) else {
        return true;
    };
    pids.iter().take(found).any(|pid| process(*pid).is_some())
}

#[cfg(unix)]
pub(crate) fn try_kill_group(pid: u32) -> std::io::Result<bool> {
    signal_group_by(pid, libc::SIGKILL, send)
}

/// Freezes the group `pid` leads and every group its descendants run in, as `timeout` gives its
/// command one. Returns the groups, for [`thaw`]. Before it freezes any but the first, `note` is
/// given each process in them with its group.
#[cfg(unix)]
pub(crate) fn freeze(pid: u32, mut note: impl FnMut(&[[u32; 2]])) -> Vec<u32> {
    let mut frozen = vec![pid];
    let _ = signal_group(pid, libc::SIGSTOP);
    // One that hadn't stopped yet may have started another since it was listed.
    loop {
        let all = processes();
        let groups = groups_under(&all, &frozen, std::process::id());
        let mut more = groups.clone();
        more.retain(|group| !frozen.contains(group));
        if more.is_empty() {
            return frozen;
        }
        let theirs = all.iter().filter(|p| groups.contains(&p[2]));
        note(&theirs.map(|p| [p[0], p[2]]).collect::<Vec<_>>());
        for group in &more {
            let _ = signal_group(*group, libc::SIGSTOP);
        }
        frozen.append(&mut more);
    }
}

#[cfg(unix)]
pub(crate) fn is_in_group(pid: u32, group: u32) -> bool {
    // SAFETY: a plain query about a process id; no memory is passed.
    #[allow(unsafe_code)]
    let its = unsafe { libc::getpgid(pid as libc::pid_t) };
    u32::try_from(its) == Ok(group)
}

/// Windows writes no groups down.
#[cfg(not(unix))]
pub(crate) fn is_in_group(_pid: u32, _group: u32) -> bool {
    false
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

/// Asked of the kernel, never of `ps`: reading a command's output can wait on an unrelated process
/// here ([`boot_second`]).
#[cfg(target_os = "macos")]
fn processes() -> Vec<[u32; 3]> {
    // SAFETY: without a buffer the call only answers how many processes there are.
    #[allow(unsafe_code)]
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    // Twice the room, for those that start in between.
    let mut pids: Vec<libc::pid_t> = vec![0; usize::try_from(count).unwrap_or(0) * 2];
    let size = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
    // SAFETY: the call writes at most `size` bytes of the live buffer `pids`.
    #[allow(unsafe_code)]
    let found = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(usize::try_from(found).unwrap_or(0));
    pids.into_iter().filter_map(process).collect()
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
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
/// group `me` is in, nor one that a process from elsewhere leads: others may be in that.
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
        under.extend(more);
        // Its leader can be found after it, so each is looked at again.
        for process in &under {
            let leader = all.iter().find(|p| p[0] == process[2]);
            if !found.contains(&process[2]) && leader.is_none_or(|p| under.contains(p)) {
                found.push(process[2]);
            }
        }
    }
}

#[cfg(windows)]
pub(crate) fn try_kill_group(pid: u32) -> std::io::Result<bool> {
    let status = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    was_stopped(pid, status)
}

/// What a `taskkill` of `pid` that returned `status` did. Having nothing left to stop is fine, as it
/// is for a signal, but only when Windows says too that the process is gone.
#[cfg(windows)]
fn was_stopped(pid: u32, status: std::process::ExitStatus) -> std::io::Result<bool> {
    use crate::winfile::{WindowsProcess, windows_process};
    const NOT_FOUND: i32 = 128;
    if status.success() {
        return Ok(true);
    }
    if status.code() == Some(NOT_FOUND) && windows_process(pid) == WindowsProcess::Gone {
        return Ok(false);
    }
    Err(std::io::Error::other(format!("taskkill returned {status}")))
}

pub fn kill_group(pid: u32) {
    let _ = try_kill_group(pid);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn every_process_knows_another_by_the_same_exact_token() {
        if let Ok(told) = std::env::var("OURO_TEST_TOKEN") {
            let (pid, token) = told.split_once(' ').unwrap();
            let found = inspect_exactly(pid.parse().unwrap()).unwrap().unwrap();
            assert_eq!(found.start_token.to_string(), token);
            return;
        }
        let me = std::process::id();
        let token = inspect_exactly(me).unwrap().unwrap().start_token;
        for (zone, locale) in [("UTC", "C"), ("Asia/Tokyo", "fr_FR.UTF-8")] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("OURO_TEST_TOKEN", format!("{me} {token}"))
                .env("TZ", zone)
                .env("LC_ALL", locale)
                .status()
                .unwrap();
            assert!(status.success());
        }
    }

    /// The system rarely lets a shell run between two signals to its group. Here it always may: each
    /// child is signalled well before its parent.
    #[cfg(unix)]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn no_shell_says_that_its_child_was_killed_when_its_group_is() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;
        use std::time::{Duration, Instant};
        // Two shells, each waiting for a child, as in a job.
        let script = "(/bin/sh -c 'echo READY; sleep 60; echo late'); echo late";
        let said_after_kill = |freezes: bool| {
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("log");
            let out = std::fs::File::create(&log).unwrap();
            let mut shell = Command::new("/bin/sh")
                .args(["-c", script])
                .stdout(out.try_clone().unwrap())
                .stderr(out)
                .process_group(0)
                .spawn()
                .unwrap();
            let group = shell.id().to_string();
            let members = || -> Vec<i32> {
                let found = Command::new("pgrep").args(["-g", &group]).output().unwrap();
                let found = String::from_utf8(found.stdout).unwrap();
                found.lines().map(|pid| pid.parse().unwrap()).collect()
            };
            let end = Instant::now() + Duration::from_secs(20);
            while std::fs::read_to_string(&log).unwrap() != "READY\n" || members().len() < 3 {
                assert!(Instant::now() < end, "the shells never started");
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut youngest_first = members();
            youngest_first.sort_unstable_by(|a, b| b.cmp(a));
            signal_group_by(shell.id(), libc::SIGKILL, |to, signal| {
                if to > 0 {
                    return send(to, signal);
                }
                for pid in &youngest_first {
                    if freezes || signal != libc::SIGSTOP {
                        send(*pid, signal)?;
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
                Ok(true)
            })
            .unwrap();
            shell.wait().unwrap();
            std::fs::read_to_string(&log).unwrap()
        };
        let unfrozen = said_after_kill(false);
        assert!(unfrozen.contains("Killed"), "{unfrozen}");
        assert_eq!(said_after_kill(true), "READY\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_group_asked_to_end_is_never_frozen() {
        let sent = std::cell::RefCell::new(Vec::new());
        // No process has this id, so it isn't in its own group and is asked by itself too.
        let ended = signal_group_by(i32::MAX as u32, libc::SIGTERM, |to, signal| {
            sent.borrow_mut().push((to, signal));
            Ok(true)
        });
        assert!(ended.is_ok());
        let asked = [-i32::MAX, i32::MAX].map(|to| (to, libc::SIGTERM));
        assert_eq!(sent.into_inner(), asked);
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_command_that_just_ended_leaves_nothing_to_stop_and_a_running_one_does() {
        use std::os::windows::process::ExitStatusExt;
        use std::process::{Command, ExitStatus};
        // `Child` keeps its handle, so Windows gives its id to no other process.
        let mut over = Command::new("cmd").args(["/C", "exit 0"]).spawn().unwrap();
        over.wait().unwrap();
        assert!(!try_kill_group(over.id()).unwrap());

        let mut runs = Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let not_found = ExitStatus::from_raw(128);
        assert!(was_stopped(runs.id(), not_found).is_err(), "it still runs");
        assert!(try_kill_group(runs.id()).unwrap());
        runs.wait().unwrap();
        assert!(!is_alive(runs.id()));
    }

    #[test]
    fn the_boot_time_is_read_on_each_system() {
        let linux = "cpu 1 2 3\nctxt 99\nbtime 1798044900\nprocesses 7\n";
        assert_eq!(parse_boot(linux), Some(1_798_044_900));
        assert_eq!(parse_boot(""), None);
        #[cfg(unix)]
        assert!(booted_at().unwrap() < std::time::SystemTime::now());
    }

    #[test]
    fn a_process_being_reaped_has_ended() {
        for (state, zombie) in [("S", false), ("T", false), ("Z", true), ("X", true)] {
            let stat = format!("42 (a) b) {state} 1{} 99 0", " 0".repeat(17));
            let found = parse_linux_stat(&stat).unwrap();
            assert_eq!((found.start_token, found.zombie), (99, zombie), "{state}");
        }
    }

    /// macOS can't make a pipe that other new processes never inherit: it is marked just after it is
    /// made. A process started in between holds a command's output open until it ends itself, so a
    /// look at a process or the boot time must need no command at all.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_look_starts_no_other_process() {
        let ended = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact"])
            .arg("procinfo::tests::looks_where_nothing_can_start")
            .status()
            .unwrap();
        assert_eq!(ended.code(), Some(LOOKED), "{ended}");
    }

    /// A helper that ran no test ends with 0, so the one that looked says so itself.
    #[cfg(target_os = "macos")]
    const LOOKED: i32 = 42;

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "run by a_look_starts_no_other_process, in a process of its own"]
    fn looks_where_nothing_can_start() {
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: the pointer is to a live value.
        #[allow(unsafe_code)]
        let limited = unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &none) };
        assert_eq!(limited, 0);
        assert!(
            std::process::Command::new("/usr/bin/true")
                .status()
                .is_err()
        );
        assert!(booted_at().is_some());
        let me = std::process::id();
        assert!(inspect(me).unwrap().is_some());
        // SAFETY: both calls take and return plain integers.
        #[allow(unsafe_code)]
        let (parent, group) = unsafe { (libc::getppid(), libc::getpgid(0)) };
        assert!(processes().contains(&[me, parent as u32, group as u32]));
        std::process::exit(LOOKED);
    }

    /// Jobs saved before macOS was asked without `ps` keep the token `ps` gave them.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_kernel_says_what_ps_says() {
        let mut ended = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        while !exited(&mut ended).unwrap() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        for (pid, zombie) in [(std::process::id(), false), (ended.id(), true)] {
            let ps = std::process::Command::new("/bin/ps")
                .args(["-o", "stat=,lstart=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let ps = parse_ps(&String::from_utf8_lossy(&ps.stdout)).unwrap();
            assert_eq!(ps.zombie, zombie);
            let native = inspect(pid).unwrap().unwrap();
            assert_eq!(native.zombie, ps.zombie);
            assert!(native.start_unix_us.is_some());
            assert_eq!(inspect(pid).unwrap(), Some(native));
        }
        ended.wait().unwrap();
        assert_eq!(inspect(ended.id()).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_command_is_held_with_the_groups_under_it_and_nothing_else() {
        // The daemon (10) runs a shell (20) whose `timeout` (21) has a group of its own, with a
        // command in it (22) and one whose parent is gone (23). 30 is another command, whose group
        // one of the shell's (26) has joined.
        let all = [
            [10, 1, 10],
            [20, 10, 20],
            [21, 20, 21],
            [22, 21, 21],
            [23, 1, 21],
            [24, 23, 24],
            [25, 20, 10],
            [30, 10, 30],
            [26, 20, 30],
        ];
        assert_eq!(groups_under(&all, &[20], 10), [20, 21, 24]);
    }

    #[test]
    fn process_identity_requires_native_evidence_for_a_legacy_mac_record() {
        let process = ProcInfo {
            start_token: 42,
            start_unix_us: Some(1_798_500_000_123_456),
            zombie: false,
        };
        assert_eq!(
            process.matches_start(0, process.start_unix_us, u64::MAX),
            Some(true)
        );
        assert_eq!(process.matches_start(0, Some(1), u64::MAX), Some(false));
        assert_eq!(process.saved_token(), 0);
        assert_eq!(process.matches_start(0, None, u64::MAX), None);
        assert_eq!(
            process.matches_start(42, None, u64::MAX),
            if cfg!(target_os = "macos") {
                None
            } else {
                Some(true)
            },
        );
        let unknown = ProcInfo {
            start_unix_us: None,
            ..process
        };
        assert_eq!(unknown.matches_start(42, Some(42), u64::MAX), None);
    }

    #[test]
    fn process_identity_from_when_something_was_written_leaves_a_close_call_open() {
        let start = 1_798_500_000_000_000;
        let process = ProcInfo {
            start_token: 42,
            start_unix_us: Some(start),
            zombie: false,
        };
        for (written, same) in [
            (start, Some(true)),
            (start + CLOSE_CALL_US, Some(true)),
            (start + CLOSE_CALL_US + 1, None),
            (start - 1, None),
            (start - CLOSE_CALL_US, None),
            (start - CLOSE_CALL_US - 1, Some(false)),
        ] {
            assert_eq!(process.matches_written(written), same, "{written}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn process_identity_knows_when_a_process_started_and_which_start_of_the_machine_this_is() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_micros() as u64;
        let process = inspect(child.id()).unwrap().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        // Linux gives the machine's start in whole seconds.
        assert!(process.started_us().unwrap().abs_diff(now) < 10_000_000);
        assert_eq!(boot_session_id().unwrap().len(), 36);
        assert_eq!(boot_session_id(), boot_session_id());
    }

    #[test]
    fn process_identity_reads_only_the_complete_last_mac_argument() {
        let pack = |argc: i32, text: &[u8]| {
            let mut bytes = argc.to_ne_bytes().to_vec();
            bytes.extend_from_slice(text);
            bytes
        };
        let args = pack(3, b"/bin/sh\0\0\0sh\0command\0/job/exit\0PRIVATE=value\0");
        assert_eq!(last_mac_argument(&args), Some(b"/job/exit".as_slice()));
        for last in [
            b"/other/exit".as_slice(),
            b"/job/exit/suffix",
            b"prefix/job/exit",
        ] {
            let mut text = b"/bin/sh\0sh\0/job/exit\0".to_vec();
            text.extend_from_slice(last);
            text.push(0);
            assert_ne!(
                last_mac_argument(&pack(3, &text)),
                Some(b"/job/exit".as_slice())
            );
        }
        for bytes in [
            vec![],
            pack(0, b"/bin/sh\0sh\0"),
            pack(-1, b"/bin/sh\0sh\0"),
            pack(2, b"/bin/sh\0sh\0truncated"),
            pack(3, b"/bin/sh\0sh\0last\0"),
        ] {
            assert_eq!(last_mac_argument(&bytes), None);
        }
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
