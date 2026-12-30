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
/// which says nothing about the process. This asks the kernel what `ps` asks it, so it needs no
/// new process.
#[cfg(target_os = "macos")]
pub fn inspect(pid: u32) -> std::io::Result<Option<ProcInfo>> {
    /// `struct kinfo_proc` (<sys/sysctl.h>), which starts with the start time's seconds.
    const SIZE: usize = 648;
    const STATE: usize = 36;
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
    match (len, found.first_chunk()) {
        (0, _) => Ok(None),
        (SIZE, Some(seconds)) => Ok(Some(ProcInfo {
            start_token: fnv(&ps_start(i64::from_ne_bytes(*seconds))?),
            zombie: u32::from(found[STATE]) == libc::SZOMB,
        })),
        _ => Err(std::io::ErrorKind::InvalidData.into()),
    }
}

/// A start time as `ps -o lstart=` prints it. Saved tokens are hashes of that text, so a job
/// started before an update is still known after it.
#[cfg(target_os = "macos")]
fn ps_start(seconds: libc::time_t) -> std::io::Result<String> {
    let locale = ps_locale()?;
    let mut text = [0u8; 256];
    // SAFETY: a `tm` may be all zeroes, every pointer is to a live value, `strftime_l` writes at
    // most the size it is given, and `locale` is null (the C locale) or never freed.
    #[allow(unsafe_code)]
    let len = unsafe {
        let mut local: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&seconds, &mut local).is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let buffer = text.as_mut_ptr().cast();
        libc::strftime_l(buffer, text.len(), c"%c".as_ptr(), &local, locale)
    };
    if len == 0 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let text = String::from_utf8_lossy(&text[..len]);
    Ok(text.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// The locale `ps` prints dates in: the environment's, or C (null) when that one isn't installed.
#[cfg(target_os = "macos")]
fn ps_locale() -> std::io::Result<libc::locale_t> {
    static LOCALE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    if let Some(known) = LOCALE.get() {
        return Ok(*known as libc::locale_t);
    }
    // SAFETY: the name is a C string and there is no base locale to take over.
    #[allow(unsafe_code)]
    let locale = unsafe { libc::newlocale(libc::LC_ALL_MASK, c"".as_ptr(), std::ptr::null_mut()) };
    if locale.is_null() {
        let e = std::io::Error::last_os_error();
        // Taking C for a locale that only couldn't be read now would change every token.
        if let Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::EINTR) = e.raw_os_error() {
            return Err(e);
        }
    }
    Ok(*LOCALE.get_or_init(|| locale as usize) as libc::locale_t)
}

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

/// Whether `pid` still runs. One that couldn't be looked at counts as running.
pub fn is_alive(pid: u32) -> bool {
    inspect(pid).map_or(true, |found| found.is_some_and(|p| !p.zombie))
}

/// When this machine last started; `None` when this system can't say.
pub fn booted_at() -> Option<std::time::SystemTime> {
    boot_second().map(|s| std::time::UNIX_EPOCH + std::time::Duration::from_secs(s))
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
            return Ok(info.si_pid() != 0);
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

/// The processes that still run in the session or the group that process `first` started, whoever
/// owns them. While there is one, no new process gets that id. A command can leave the group, as
/// `timeout` does, and stay in the session. An error means the look itself failed.
#[cfg(target_os = "macos")]
pub fn members(first: u32) -> std::io::Result<Vec<u32>> {
    /// As in [`group_runs`]: it answers for none that has ended.
    const SHORT_INFO: libc::c_int = 13;
    let Ok(first @ 2..) = libc::pid_t::try_from(first) else {
        return Ok(Vec::new());
    };
    let mut info = [0u8; 64];
    // SAFETY: each call takes plain integers, or writes at most the size it is given of the live
    // buffer it points to. Without a buffer, the listing only says how many there are.
    #[allow(unsafe_code)]
    unsafe {
        let count = libc::proc_listallpids(std::ptr::null_mut(), 0);
        // Some start between the two calls.
        let mut pids = vec![0 as libc::pid_t; usize::try_from(count).unwrap_or(0) + 256];
        let size = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
        let found = libc::proc_listallpids(pids.as_mut_ptr().cast(), size);
        if count <= 0 || found <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        pids.truncate(found.unsigned_abs() as usize);
        pids.retain(|pid| {
            let buffer = info.as_mut_ptr().cast();
            *pid > 1
                && (libc::getsid(*pid) == first || libc::getpgid(*pid) == first)
                && libc::proc_pidinfo(*pid, SHORT_INFO, 0, buffer, info.len() as libc::c_int) > 0
        });
        Ok(pids.into_iter().map(i32::unsigned_abs).collect())
    }
}

/// The processes that still run in the session or the group that process `first` started, whoever
/// owns them. While there is one, no new process gets that id. A command can leave the group, as
/// `timeout` does, and stay in the session. An error means the look itself failed.
#[cfg(target_os = "linux")]
pub fn members(first: u32) -> std::io::Result<Vec<u32>> {
    let mut running = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse().ok()) else {
            continue;
        };
        // One that ends meanwhile, or that this user may not see, isn't counted.
        let Ok(stat) = std::fs::read(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let stat = String::from_utf8_lossy(&stat);
        if linux_group_and_session(&stat).is_some_and(|ids| ids.contains(&first))
            && parse_linux_stat(&stat).is_some_and(|p| !p.zombie)
        {
            running.push(pid);
        }
    }
    Ok(running)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub fn members(_: u32) -> std::io::Result<Vec<u32>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Windows has no process groups or sessions like these.
#[cfg(windows)]
pub fn members(_: u32) -> std::io::Result<Vec<u32>> {
    Ok(Vec::new())
}

/// The process group and session in `/proc/<pid>/stat`, two and three fields after the state.
#[cfg(any(target_os = "linux", test))]
fn linux_group_and_session(stat: &str) -> Option<[u32; 2]> {
    let mut rest = stat[stat.rfind(')')? + 1..].split_whitespace().skip(2);
    Some([rest.next()?.parse().ok()?, rest.next()?.parse().ok()?])
}

/// Waits until `child` has ended, without reaping it (see [`exited`]), and says whether a signal
/// ended it.
#[cfg(unix)]
pub fn ended_by_signal(child: &std::process::Child) -> bool {
    loop {
        // SAFETY: `waitid` writes only the `siginfo_t` it is given, which is plain C data that may
        // be all zeroes.
        #[allow(unsafe_code)]
        let (answer, how) = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let flags = libc::WEXITED | libc::WNOWAIT;
            let answer = libc::waitid(libc::P_PID, child.id(), &mut info, flags);
            (answer, info.si_code)
        };
        if answer == 0 {
            return how == libc::CLD_KILLED || how == libc::CLD_DUMPED;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// Waits until `child` has ended, and says whether something else may have ended it. Windows keeps
/// only a code, so this is any but zero: a job's shell gives that when it ends by itself.
#[cfg(windows)]
pub fn ended_by_signal(child: &std::process::Child) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    let mut code = 0;
    // SAFETY: `child` keeps its handle open for both calls, and `code` is writable.
    #[allow(unsafe_code)]
    unsafe {
        WaitForSingleObject(child.as_raw_handle(), INFINITE) == WAIT_OBJECT_0
            && GetExitCodeProcess(child.as_raw_handle(), &mut code) != 0
            && code != 0
    }
}

/// Whether process `pid` has `file` open. `false` also when this system can't say.
#[cfg(target_os = "linux")]
pub fn holds_open(pid: u32, file: &std::path::Path) -> bool {
    let Some(wanted) = linux_file_id(file) else {
        return false;
    };
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|fd| linux_file_id(&fd.path()).as_ref() == Some(&wanted))
}

/// Whether process `pid` has `file` open. `false` also when this system can't say.
#[cfg(target_os = "macos")]
pub fn holds_open(pid: u32, file: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    /// `PROC_PIDFDVNODEINFO` and its answer, `struct vnode_fdinfo` (<sys/proc_info.h>).
    const FILE_INFO: libc::c_int = 1;
    const SIZE: usize = 176;
    const DEVICE: usize = 24;
    const INODE: usize = 32;
    let (Ok(pid), Ok(file)) = (libc::pid_t::try_from(pid), std::fs::metadata(file)) else {
        return false;
    };
    let mut open = [libc::proc_fdinfo {
        proc_fd: 0,
        proc_fdtype: 0,
    }; 1024];
    let mut info = [0u8; SIZE];
    // SAFETY: each call writes at most the size it is given of the live buffer it points to.
    #[allow(unsafe_code)]
    unsafe {
        let size = std::mem::size_of_val(&open) as libc::c_int;
        let list = open.as_mut_ptr().cast();
        let bytes = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, list, size);
        let count = usize::try_from(bytes).unwrap_or(0) / std::mem::size_of::<libc::proc_fdinfo>();
        open.iter()
            .take(count)
            .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
            .any(|fd| {
                let buffer = info.as_mut_ptr().cast();
                let size = SIZE as libc::c_int;
                libc::proc_pidfdinfo(pid, fd.proc_fd, FILE_INFO, buffer, size) == size
                    && info[DEVICE..DEVICE + 4] == (file.dev() as u32).to_ne_bytes()
                    && info[INODE..INODE + 8] == file.ino().to_ne_bytes()
            })
    }
}

/// Whether process `pid` has `file` open. `false` also when this system can't say.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn holds_open(_: u32, _: &std::path::Path) -> bool {
    false
}

#[cfg(unix)]
pub fn kill_group(pid: u32) {
    let _ = signal_group(pid, libc::SIGKILL);
}

/// Kills the group process `pid` started, and what left that group and stayed in its session.
pub(crate) fn kill_session(pid: u32) {
    // Listed first: the group's end can leave nothing that names the session.
    let left = members(pid).unwrap_or_default();
    kill_group(pid);
    #[cfg(unix)]
    for member in left {
        if let Ok(member @ 2..) = i32::try_from(member) {
            let _ = send(member, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    drop(left);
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
    fn a_process_group_and_session_are_read_past_any_name() {
        let stat = "41 (a) b (c) S 1 40 39 0 -1 4194560";
        assert_eq!(linux_group_and_session(stat), Some([40, 39]));
        assert_eq!(linux_group_and_session("41 (a"), None);
    }

    /// Checks the fixed offsets into the kernel's answers against real processes.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn what_a_process_left_running_is_found_and_says_who_holds_a_file() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let (log, other) = (dir.path().join("log"), dir.path().join("other"));
        std::fs::write(&other, "").unwrap();
        let mut first = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 60 &"])
            .stdout(std::fs::File::create(&log).unwrap())
            .process_group(0)
            .spawn()
            .unwrap();
        let id = first.id();
        assert!(!ended_by_signal(&first));
        first.wait().unwrap();
        let left = members(id).unwrap();
        assert_eq!(left.len(), 1);
        assert_ne!(left, [id]);
        assert!(holds_open(left[0], &log));
        assert!(!holds_open(left[0], &other));
        kill_session(id);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !members(id).unwrap().is_empty() {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn the_boot_time_is_read_on_each_system() {
        let linux = "cpu 1 2 3\nctxt 99\nbtime 1798044900\nprocesses 7\n";
        assert_eq!(parse_boot(linux), Some(1_798_044_900));
        assert_eq!(parse_boot(""), None);
        #[cfg(unix)]
        assert!(booted_at().unwrap() < std::time::SystemTime::now());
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
        assert!(inspect(std::process::id()).unwrap().is_some());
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
        for (pid, zombie) in [(std::process::id(), false), (1, false), (ended.id(), true)] {
            let ps = std::process::Command::new("/bin/ps")
                .args(["-o", "stat=,lstart=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let ps = parse_ps(&String::from_utf8_lossy(&ps.stdout)).unwrap();
            assert_eq!(ps.zombie, zombie);
            assert_eq!(inspect(pid).unwrap(), Some(ps));
        }
        ended.wait().unwrap();
        assert_eq!(inspect(ended.id()).unwrap(), None);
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
