//! What a background job still runs once its shell is gone. Windows keeps no groups or sessions
//! to find it by, so a job's processes share a named job object. The name lasts while a process has
//! the object open, so the shell is handed it in a way that what the shell starts inherits.

use crate::winfile::{WindowsProcess, creation_stamp, windows_process};
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::Child;
use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, OpenJobObjectW, TerminateJobObject,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemTimeAsFileTime, GetTickCount64};
use windows_sys::Win32::System::SystemServices::{JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// Shared by every sign-in session: the daemon can come back in another one than it left.
fn wide(name: &str) -> Vec<u16> {
    format!("Global\\{name}")
        .encode_utf16()
        .chain([0])
        .collect()
}

/// Puts `child`, which must not have started anything yet, in a new job object called `name`, and
/// keeps that findable for as long as the returned handle or what `child` starts is there.
pub(crate) fn name_job(child: &Child, name: &str) -> io::Result<OwnedHandle> {
    let name = wide(name);
    // SAFETY: the name is terminated and outlives the call. The handle is checked, then owned here
    // alone, and `child` and the pseudo handle of this process are valid for each call. The copy
    // made in the child is the child's to close.
    #[allow(unsafe_code)]
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), name.as_ptr());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut copy = std::ptr::null_mut();
        if AssignProcessToJobObject(raw, child.as_raw_handle()) == 0
            || DuplicateHandle(
                GetCurrentProcess(),
                raw,
                child.as_raw_handle(),
                &mut copy,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }
}

fn open(name: &str) -> io::Result<Option<OwnedHandle>> {
    let name = wide(name);
    // SAFETY: the name is terminated and outlives the call, and the checked handle is owned once.
    #[allow(unsafe_code)]
    unsafe {
        let raw = OpenJobObjectW(JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE, 0, name.as_ptr());
        if !raw.is_null() {
            return Ok(Some(OwnedHandle::from_raw_handle(raw)));
        }
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == i32::try_from(ERROR_FILE_NOT_FOUND).ok() {
        return Ok(None);
    }
    Err(e)
}

/// The processes in the job object `name`, or `None` when no process has it open.
pub fn named_members(name: &str) -> io::Result<Option<Vec<u32>>> {
    let Some(job) = open(name)? else {
        return Ok(None);
    };
    let pids = crate::winjob::members(job.as_raw_handle())?;
    Ok(Some(
        pids.into_iter()
            .filter_map(|p| u32::try_from(p).ok())
            .collect(),
    ))
}

/// Ends every process in the job object `name`, and says whether there is such an object.
pub fn end_named(name: &str) -> io::Result<bool> {
    let Some(job) = open(name)? else {
        return Ok(false);
    };
    // SAFETY: the handle was opened with the right to end the job, and is open for this call.
    #[allow(unsafe_code)]
    if unsafe { TerminateJobObject(job.as_raw_handle(), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

/// When process `pid` was created, which tells it from a later one with its id; `None` when there
/// is none or it can't be asked.
pub fn created_at(pid: u32) -> Option<u64> {
    creation_stamp(pid)
}

/// When the machine started, on the clock of [`created_at`].
fn boot_stamp() -> u64 {
    let mut now = windows_sys::Win32::Foundation::FILETIME::default();
    // SAFETY: the first call writes only the FILETIME it is given; the second takes nothing.
    #[allow(unsafe_code)]
    let up_ms = unsafe {
        GetSystemTimeAsFileTime(&mut now);
        GetTickCount64()
    };
    let now = (u64::from(now.dwHighDateTime) << 32) | u64::from(now.dwLowDateTime);
    now.saturating_sub(up_ms.saturating_mul(10_000))
}

/// What the process that had the id `first`, created at `since` (0 when unknown), may have started
/// and still runs. For a job with no job object: Windows still names a lost process as the parent,
/// but another can have had its id, so none of these is known to be the job's.
pub fn may_be_left(first: u32, since: u64) -> io::Result<Vec<u32>> {
    if since != 0 && since < boot_stamp() {
        return Ok(Vec::new());
    }
    // One that has the id now started only what is younger than itself.
    let next = created_at(first).filter(|at| *at != since);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut left = Vec::new();
    // SAFETY: the checked snapshot is owned once and open for every call, and `entry` is writable
    // and carries its own size, as both calls ask.
    #[allow(unsafe_code)]
    unsafe {
        let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let _snapshot = OwnedHandle::from_raw_handle(raw);
        let mut more = Process32FirstW(raw, &mut entry);
        while more != 0 {
            let pid = entry.th32ProcessID;
            if entry.th32ParentProcessID == first
                && pid != first
                && windows_process(pid) != WindowsProcess::Gone
                && created_at(pid).is_none_or(|at| at >= since && next.is_none_or(|next| at < next))
            {
                left.push(pid);
            }
            more = Process32NextW(raw, &mut entry);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != i32::try_from(ERROR_NO_MORE_FILES).ok() {
            return Err(e);
        }
    }
    Ok(left)
}
