//! What a Windows file is, read from the file itself, removing exactly that socket file, and
//! whether a process is provably gone.
//!
//! Windows marks an AF_UNIX socket file only by its reparse tag, and stable Rust reads neither
//! that tag nor a file's identity. The daemon's sense socket needs both: to take over only a
//! socket a dead daemon of its own bundle left, and to remove only the socket file it made.
//! Every file here is opened as a reparse point (never followed), sharing everything.

use std::fs::File;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo,
    FileDispositionInfo, FileDispositionInfoEx, FileIdInfo, GetFileInformationByHandleEx,
    SetFileInformationByHandle,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// `IO_REPARSE_TAG_AF_UNIX` (winnt.h).
const IO_REPARSE_TAG_AF_UNIX: u32 = 0x8000_0023;

/// Which file this is, and whether it is an AF_UNIX socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsFile {
    /// The volume's serial number.
    pub volume: u64,
    /// The file's 128-bit id on that volume (`FILE_ID_INFO`), unique on NTFS and ReFS alike.
    pub id: u128,
    /// The file is a reparse point tagged `IO_REPARSE_TAG_AF_UNIX`.
    pub af_unix_socket: bool,
}

impl WindowsFile {
    /// `<volume>:<id>` in hex, the form a daemon records.
    pub fn id_text(&self) -> String {
        format!("{:016x}:{:032x}", self.volume, self.id)
    }
}

fn open(path: &Path, access: u32) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// Fills `info` (a `#[repr(C)]` windows-sys struct) with `class` for `file`.
fn query<T: Copy + Default>(file: &File, class: i32) -> io::Result<T> {
    let mut info = T::default();
    let handle: HANDLE = file.as_raw_handle();
    let size = u32::try_from(std::mem::size_of::<T>())
        .map_err(|_| io::Error::other("file information too large"))?;
    // SAFETY: `handle` is an open handle borrowed from `file` for the length of this call, and
    // `info` is a writable value of exactly `size` bytes of the type `class` fills.
    #[allow(unsafe_code)]
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            class,
            (&mut info as *mut T).cast::<core::ffi::c_void>(),
            size,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

pub(crate) fn facts(file: &File) -> io::Result<WindowsFile> {
    let tag: FILE_ATTRIBUTE_TAG_INFO = query(file, FileAttributeTagInfo)?;
    let id: FILE_ID_INFO = query(file, FileIdInfo)?;
    Ok(WindowsFile {
        volume: id.VolumeSerialNumber,
        id: u128::from_le_bytes(id.FileId.Identifier),
        af_unix_socket: tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && tag.ReparseTag == IO_REPARSE_TAG_AF_UNIX,
    })
}

/// What the file at `path` is (the file itself, not what a reparse point there leads to).
pub fn windows_file(path: &Path) -> io::Result<WindowsFile> {
    facts(&open(path, FILE_READ_ATTRIBUTES)?)
}

/// Sets `info` (a disposition struct) on `file`, which marks it for deletion.
fn dispose<T>(file: &File, class: i32, info: &T) -> bool {
    let Ok(size) = u32::try_from(std::mem::size_of::<T>()) else {
        return false;
    };
    let handle: HANDLE = file.as_raw_handle();
    // SAFETY: `handle` is an open handle borrowed from `file`, opened with DELETE access, and
    // `info` is a readable value of exactly `size` bytes of the type `class` reads.
    #[allow(unsafe_code)]
    let ok = unsafe {
        SetFileInformationByHandle(
            handle,
            class,
            (info as *const T).cast::<core::ffi::c_void>(),
            size,
        )
    };
    ok != 0
}

/// Removes the AF_UNIX socket file at `path` only if it is still `expected`, checked and deleted
/// through one handle, so nothing put at the path in between is touched. `Ok(false)` when it is
/// another file, or not an AF_UNIX socket whatever `expected` says.
pub fn remove_windows_socket(path: &Path, expected: &WindowsFile) -> io::Result<bool> {
    remove_matching(path, |found| found.af_unix_socket && found == *expected)
}

pub(crate) fn remove_matching(
    path: &Path,
    matches: impl FnOnce(WindowsFile) -> bool,
) -> io::Result<bool> {
    let file = open(path, DELETE | FILE_READ_ATTRIBUTES)?;
    let found = facts(&file)?;
    if !matches(found) {
        return Ok(false);
    }
    // POSIX semantics free the name at once; a volume without them deletes on close.
    let posix = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    if !dispose(&file, FileDispositionInfoEx, &posix)
        && !dispose(
            &file,
            FileDispositionInfo,
            &FILE_DISPOSITION_INFO { DeleteFile: true },
        )
    {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

/// What can be proven about a Windows process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsProcess {
    /// It exists and has not exited, or it exists and may not be inspected.
    Running,
    /// No process has this id, or the one that had it has exited.
    Gone,
    /// Zero or an id Windows doesn't hand out, or the check itself failed.
    Unknown,
}

/// `STILL_ACTIVE`: the exit code a running process reports.
const STILL_ACTIVE: u32 = 0x103;

/// Whether the process `pid` is running, gone, or can't be told.
pub fn windows_process(pid: u32) -> WindowsProcess {
    // Zero is never a process, and Windows hands out multiples of four in practice (not a
    // documented guarantee). Either way such an id is only ever unknown, never gone.
    if pid == 0 || !pid.is_multiple_of(4) {
        return WindowsProcess::Unknown;
    }
    // SAFETY: OpenProcess takes plain values and returns either null or a handle this function
    // owns and closes below.
    #[allow(unsafe_code)]
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        let code = io::Error::last_os_error().raw_os_error();
        return if code == i32::try_from(ERROR_INVALID_PARAMETER).ok() {
            WindowsProcess::Gone
        } else if code == i32::try_from(ERROR_ACCESS_DENIED).ok() {
            WindowsProcess::Running
        } else {
            WindowsProcess::Unknown
        };
    }
    let mut exit = 0u32;
    // SAFETY: `handle` is the open process handle from above, and `exit` is a writable u32.
    #[allow(unsafe_code)]
    let ok = unsafe { GetExitCodeProcess(handle, &mut exit) };
    // SAFETY: `handle` is open and owned here, and is not used again.
    #[allow(unsafe_code)]
    unsafe {
        CloseHandle(handle);
    }
    match (ok != 0, exit) {
        // A process that exited with this very code reads as running: never a false `Gone`.
        (true, STILL_ACTIVE) => WindowsProcess::Running,
        (true, _) => WindowsProcess::Gone,
        (false, _) => WindowsProcess::Unknown,
    }
}

/// Whether the process that had `pid` at `at_ms` (Unix milliseconds) is running, gone, or can't
/// be told. Windows gives an exited process's id to another one, most of all after a reboot, so
/// an id in use now is not that process when the one that has it started later. Where that one
/// may not be inspected, as another account's may not, it is when Windows itself started later.
/// Both times follow the wall clock, which can be set: a caller about to act on `Gone` checks
/// something else too.
pub fn windows_process_from(pid: u32, at_ms: u64) -> WindowsProcess {
    let now = windows_process(pid);
    if now != WindowsProcess::Running {
        return now;
    }
    let since = started_at_ms(pid).or_else(booted_at_ms);
    if since.is_some_and(|since| since > at_ms) {
        return WindowsProcess::Gone;
    }
    now
}

/// When this Windows started, in Unix milliseconds.
fn booted_at_ms() -> Option<u64> {
    // SAFETY: GetTickCount64 takes nothing and returns the milliseconds since Windows started.
    #[allow(unsafe_code)]
    let uptime = unsafe { GetTickCount64() };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(now.as_millis()).ok()?.checked_sub(uptime)
}

/// When the process `pid` started, in Unix milliseconds; `None` where it may not be inspected.
fn started_at_ms(pid: u32) -> Option<u64> {
    /// From 1601, where a `FILETIME` counts from, to 1970, in its units of 100 ns.
    const TO_1970: u64 = 116_444_736_000_000_000;
    // SAFETY: OpenProcess takes plain values and returns either null or a handle this function
    // owns and closes below.
    #[allow(unsafe_code)]
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut times = [FILETIME::default(); 4];
    let [started, exited, kernel, user] = &mut times;
    // SAFETY: `handle` is the open process handle from above, and all four are writable FILETIMEs.
    #[allow(unsafe_code)]
    let ok = unsafe { GetProcessTimes(handle, started, exited, kernel, user) };
    // SAFETY: `handle` is open and owned here, and is not used again.
    #[allow(unsafe_code)]
    unsafe {
        CloseHandle(handle);
    }
    let started = (u64::from(times[0].dwHighDateTime) << 32) | u64::from(times[0].dwLowDateTime);
    (ok != 0)
        .then(|| started.checked_sub(TO_1970))
        .flatten()
        .map(|since_1970| since_1970 / 10_000)
}
