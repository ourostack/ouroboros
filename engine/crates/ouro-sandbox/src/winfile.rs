//! What a Windows file is, read from the file itself, removing exactly that socket file, and
//! whether a process is provably gone.
//!
//! Windows marks an AF_UNIX socket file only by its reparse tag, and stable Rust reads neither
//! that tag nor a file's identity. The daemon's sense socket needs both: to take over only a
//! socket a dead daemon of its own bundle left, and to remove only the socket file it made.
//! Every file here is opened as a reparse point (never followed), sharing everything.

use crate::winjob::Boot;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, ExtendedFileIdType, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
    FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_ID_128, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo,
    FileDispositionInfo, FileDispositionInfoEx, FileIdInfo, GetDriveTypeW,
    GetFileInformationByHandleEx, GetFinalPathNameByHandleW, OpenFileById,
    SetFileInformationByHandle,
};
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

/// The roots of this computer's fixed drives. Network drives and empty card readers are left out,
/// since opening one can hang or ask for a disk.
fn fixed_drives() -> impl Iterator<Item = PathBuf> {
    const DRIVE_FIXED: u32 = 3;
    ('A'..='Z')
        .map(|letter| format!("{letter}:\\"))
        .filter(|root| {
            let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
            // SAFETY: `wide` is a null-terminated string that outlives the call.
            #[allow(unsafe_code)]
            let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
            kind == DRIVE_FIXED
        })
        .map(PathBuf::from)
}

/// Where the file or link whose [`WindowsFile::id_text`] is `id` is now, looked for on the volume
/// that `near` is on and on the fixed drives.
pub fn windows_path_of(id: &str, near: &Path) -> io::Result<PathBuf> {
    let (volume, number) = id.split_once(':').ok_or(io::ErrorKind::InvalidInput)?;
    let volume = u64::from_str_radix(volume, 16).map_err(io::Error::other)?;
    let number = u128::from_str_radix(number, 16).map_err(io::Error::other)?;
    let near = std::iter::once(near.to_path_buf())
        .chain(fixed_drives())
        .filter_map(|place| open(&place, FILE_READ_ATTRIBUTES).ok())
        .find(|place| facts(place).is_ok_and(|found| found.volume == volume))
        .ok_or(io::ErrorKind::NotFound)?;
    let wanted = FILE_ID_DESCRIPTOR {
        dwSize: u32::try_from(std::mem::size_of::<FILE_ID_DESCRIPTOR>())
            .map_err(io::Error::other)?,
        Type: ExtendedFileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 {
            ExtendedFileId: FILE_ID_128 {
                Identifier: number.to_le_bytes(),
            },
        },
    };
    // SAFETY: `near` is open for the length of this call, `wanted` is a complete descriptor of
    // the size it names, and null security attributes are allowed.
    #[allow(unsafe_code)]
    let handle = unsafe {
        OpenFileById(
            near.as_raw_handle(),
            &wanted,
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `handle` was just opened and nothing else owns it.
    #[allow(unsafe_code)]
    let found = unsafe { File::from_raw_handle(handle) };
    let mut path = vec![0u16; 1024];
    loop {
        let room = u32::try_from(path.len()).map_err(io::Error::other)?;
        // SAFETY: `found` is open, and `path` has `room` writable units.
        #[allow(unsafe_code)]
        let len =
            unsafe { GetFinalPathNameByHandleW(found.as_raw_handle(), path.as_mut_ptr(), room, 0) };
        let len = usize::try_from(len).map_err(io::Error::other)?;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < path.len() {
            return Ok(std::ffi::OsString::from_wide(&path[..len]).into());
        }
        path.resize(len + 1, 0);
    }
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

/// A PID can be reused. Compare the kernel's exact creation stamp, never the wall clock.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct WindowsProcessIdentity {
    created: Option<u64>,
    boot: Option<Boot>,
}

impl WindowsProcessIdentity {
    pub fn current(host: &str) -> Self {
        Self {
            created: creation_stamp(std::process::id()),
            boot: Boot::current(host),
        }
    }

    pub fn replaced(&self, pid: u32, host: &str) -> bool {
        if let Some((then, now)) = self.created.zip(creation_stamp(pid)) {
            return then != now;
        }
        // Another account's process may be inaccessible. Require proof of a new boot.
        self.boot
            .as_ref()
            .is_some_and(|before| Boot::current(host).is_some_and(|now| before.replaced_by(&now)))
    }
}

fn creation_stamp(pid: u32) -> Option<u64> {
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
    (ok != 0 && started != 0).then_some(started)
}
