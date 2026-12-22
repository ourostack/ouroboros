//! What a Windows file is, read from the file itself, and removing exactly that file.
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
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileAttributeTagInfo,
    FileDispositionInfo, FileDispositionInfoEx, FileIdInfo, GetFileInformationByHandleEx,
    SetFileInformationByHandle,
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

fn facts(file: &File) -> io::Result<WindowsFile> {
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

/// Removes the file at `path` only if it is still `expected`, checked and deleted through one
/// handle, so nothing put at the path in between is touched. `Ok(false)` when it is another file.
pub fn remove_windows_file(path: &Path, expected: &WindowsFile) -> io::Result<bool> {
    let file = open(path, DELETE | FILE_READ_ATTRIBUTES)?;
    if facts(&file)? != *expected {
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
