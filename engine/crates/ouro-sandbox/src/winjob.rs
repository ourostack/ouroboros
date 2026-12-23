//! A foreground command joins two jobs at creation. Only its owner holds the inner
//! kill-on-close job. A short-lived copy of the binary can query the outer job, so
//! it can confirm exit even when Windows is still cleaning up after a forced stop.

use ouro_core::{ForegroundScope, OsRng, random_hex};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use windows_spawn::{Child, Command, Job, Stdio};
use windows_sys::Win32::Foundation::{
    DuplicateHandle, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::JobObjects::{
    IsProcessInJob, JobObjectBasicProcessIdList, QueryInformationJobObject,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

const OBSERVE: &str = "--observe-foreground-exit";
const EXITED: &str = "exited\n";

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Boot {
    host: String,
    sequence: u32,
    uptime: u64,
}

impl Boot {
    fn current(host: &str) -> Option<Self> {
        if host.is_empty() {
            return None;
        }
        // ProcessTelemetryIdInformation (winternl.h). Microsoft requires runtime
        // linking; reject an unavailable function or an unfamiliar header.
        type Query =
            unsafe extern "system" fn(HANDLE, i32, *mut std::ffi::c_void, u32, *mut u32) -> i32;
        const TELEMETRY: i32 = 64;
        let name: Vec<_> = "ntdll.dll\0".encode_utf16().collect();
        let mut len = 0;
        // SAFETY: both names are NUL terminated, the signature is NtQueryInformationProcess's,
        // and the aligned output buffer covers the full size requested for this process.
        #[allow(unsafe_code)]
        unsafe {
            let module = GetModuleHandleW(name.as_ptr());
            if module.is_null() {
                return None;
            }
            let entry = GetProcAddress(module, c"NtQueryInformationProcess".as_ptr().cast())?;
            let query: Query = std::mem::transmute(entry);
            query(
                GetCurrentProcess(),
                TELEMETRY,
                std::ptr::null_mut(),
                0,
                &mut len,
            );
            if len < 64 {
                return None;
            }
            let mut data = vec![0u64; (len as usize).div_ceil(8)];
            let result = query(
                GetCurrentProcess(),
                TELEMETRY,
                data.as_mut_ptr().cast(),
                len,
                &mut len,
            );
            // PROCESS_TELEMETRY_ID_INFORMATION: HeaderSize, ProcessId, six u64s,
            // SessionId, BootId. Do not store the trailing process metadata.
            if result != 0
                || len < 64
                || (data[0] as u32) < 64
                || (data[0] >> 32) as u32 != std::process::id()
            {
                return None;
            }
            Some(Self {
                host: host.into(),
                sequence: (data[7] >> 32) as u32,
                uptime: GetTickCount64(),
            })
        }
    }

    fn replaced_by(&self, now: &Self) -> bool {
        // A loader attempt is not a reboot. Interrupt time must also have restarted
        // on the same machine. Sleep, hibernation and clock changes do not reset it.
        !self.host.is_empty()
            && self.host == now.host
            && self.sequence != 0
            && now.sequence != 0
            && self.sequence != now.sequence
            && now.uptime < self.uptime
    }
}

#[derive(Deserialize, Serialize)]
struct Record {
    session: String,
    boot: Option<Boot>,
    owner: Option<String>,
}

fn owner() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| random_hex(&OsRng, 16))
}

pub(crate) struct Observer {
    child: Child,
    job: Job,
    file: File,
    path: PathBuf,
}

impl Observer {
    pub(crate) fn start(scope: &ForegroundScope, job: Job) -> io::Result<Self> {
        const JOB_OBJECT_QUERY: u32 = 0x0004;
        let mut handle = std::ptr::null_mut();
        // SAFETY: borrow the live outer job, taking ownership of the returned
        // non-inheritable query-only duplicate on success.
        #[allow(unsafe_code)]
        let query = unsafe {
            let this = GetCurrentProcess();
            if DuplicateHandle(
                this,
                job.as_handle().as_raw_handle(),
                this,
                &mut handle,
                JOB_OBJECT_QUERY,
                0,
                0,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(handle)
        };
        fs::create_dir_all(&scope.directory)?;
        let path = scope
            .directory
            .join(format!("{}.job", random_hex(&OsRng, 16)));
        let mut staging = tempfile::NamedTempFile::new_in(&scope.directory)?;
        let file = staging.as_file_mut();
        let record = Record {
            session: scope.session.clone(),
            boot: Boot::current(&scope.host),
            owner: Some(owner().into()),
        };
        serde_json::to_writer(&mut *file, &record)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        let child = Command::new(std::env::current_exe()?)
            .arg(OBSERVE)
            .arg_handle(&query)?
            .stdin(Stdio::null())
            .stdout(Stdio::from_borrowed(file)?)
            .stderr(Stdio::null())
            .spawn()?;
        // The suspended command cannot run until its complete record is visible.
        let file = staging.persist_noclobber(&path).map_err(|e| e.error)?;
        Ok(Self {
            child,
            job,
            file,
            path,
        })
    }

    pub(crate) fn finish(&mut self) -> io::Result<()> {
        if !self.child.wait()?.success() {
            // If only the observer died, the daemon can still confirm the exact job.
            wait_for_members(self.job.as_handle().as_raw_handle())?;
            self.file.write_all(EXITED.as_bytes())?;
            self.file.sync_data()?;
        }
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

/// Private process entry. It can only query the job handed to it, never open a
/// job by name, terminate anything or choose where its result goes.
pub fn observe_foreground_exit() -> Option<io::Result<()>> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.as_os_str() != OBSERVE {
        return None;
    }
    Some((|| {
        let job = args
            .next()
            .and_then(|a| a.to_str()?.parse::<usize>().ok())
            .filter(|h| *h != 0 && *h != usize::MAX)
            .ok_or_else(|| io::Error::other("expected an inherited observation handle"))?;
        wait_for_members(job as HANDLE)?;
        let mut output = io::stdout().lock();
        output.write_all(EXITED.as_bytes())?;
        output.flush()
    })())
}

fn members(job: HANDLE) -> io::Result<Vec<usize>> {
    // JOBOBJECT_BASIC_PROCESS_ID_LIST is two DWORD counts and a variable array of ULONG_PTRs.
    const HEADER: usize = 8 / size_of::<usize>();
    let mut list = vec![0usize; HEADER + 1];
    loop {
        let len = u32::try_from(std::mem::size_of_val(list.as_slice()))
            .map_err(|_| io::Error::other("Windows job membership list too large"))?;
        // SAFETY: the aligned array provides `len` writable bytes for the variable
        // length list. The OS checks the handle and the count is verified below.
        #[allow(unsafe_code)]
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                list.as_mut_ptr().cast(),
                len,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                return Err(error);
            }
        } else {
            // SAFETY: the aligned header is eight initialized bytes within `list`.
            #[allow(unsafe_code)]
            let [assigned, count] = unsafe { list.as_ptr().cast::<[u32; 2]>().read() };
            if assigned == count && count as usize <= list.len() - HEADER {
                return Ok(list[HEADER..HEADER + count as usize].to_vec());
            }
        }
        list.resize(list.len() * 2, 0);
    }
}

fn wait_for_members(job: HANDLE) -> io::Result<()> {
    // A job handle isn't a waitable empty-job event. Keep the exact signaled
    // process handles until another complete snapshot shows no additional members.
    let mut exited = std::collections::HashMap::new();
    loop {
        let ids = members(job)?;
        if ids.iter().all(|pid| exited.contains_key(pid)) {
            return Ok(());
        }
        for id in ids {
            let pid = u32::try_from(id).map_err(|_| io::Error::other("invalid job member"))?;
            // SAFETY: open for observation only. Confirm job membership through the same
            // owned handle we wait on, so a recycled pid is never mistaken for a member.
            #[allow(unsafe_code)]
            unsafe {
                let raw = OpenProcess(
                    PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    pid,
                );
                if raw.is_null() {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                        continue;
                    }
                    return Err(error);
                }
                let process = OwnedHandle::from_raw_handle(raw);
                let mut member = 0;
                if IsProcessInJob(raw, job, &mut member) == 0 {
                    return Err(io::Error::last_os_error());
                }
                if member != 0 {
                    if WaitForSingleObject(raw, INFINITE) != WAIT_OBJECT_0 {
                        return Err(io::Error::last_os_error());
                    }
                    exited.insert(id, process);
                }
            }
        }
    }
}

struct Pending {
    path: PathBuf,
    file: File,
    record: Record,
}

impl Pending {
    fn confirmed(&mut self, now: Option<&Boot>) -> io::Result<bool> {
        if self
            .record
            .boot
            .as_ref()
            .zip(now)
            .is_some_and(|(old, new)| old.replaced_by(new))
        {
            return Ok(true);
        }
        self.file.rewind()?;
        let mut text = String::new();
        self.file.read_to_string(&mut text)?;
        Ok(text
            .split_once('\n')
            .is_some_and(|(_, result)| result == EXITED))
    }
}

#[derive(Default)]
struct State {
    pending: Vec<Pending>,
    stopping: bool,
}

/// Recovery keeps an open reference to every prior invocation until it has proof.
/// Losing the observer or the name of its file never releases a waiting session.
#[derive(Default)]
pub struct ForegroundExits {
    state: Mutex<State>,
    changed: Condvar,
}

impl ForegroundExits {
    pub fn recheck(&self, dir: &Path, host: &str) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Another live owner can still start a command after our first scan.
        fs::create_dir_all(dir)?;
        let pending = &mut state.pending;
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|s| s != "job") || pending.iter().any(|p| p.path == path)
            {
                continue;
            }
            let mut file = File::open(&path)?;
            let mut text = String::new();
            file.read_to_string(&mut text)?;
            let record: Record = serde_json::from_str(text.lines().next().unwrap_or_default())?;
            if record.owner.as_deref() != Some(owner()) {
                pending.push(Pending { path, file, record });
            }
        }
        let now = Boot::current(host);
        for index in (0..pending.len()).rev() {
            if pending[index].confirmed(now.as_ref())? {
                let path = &pending[index].path;
                if let Err(e) = fs::remove_file(path)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    return Err(e);
                }
                pending.swap_remove(index);
                self.changed.notify_all();
            }
        }
        Ok(())
    }

    pub fn sessions(&self) -> BTreeSet<String> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .pending
            .iter()
            .map(|p| p.record.session.clone())
            .collect()
    }

    pub fn wait(&self, session: &str) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = self
            .changed
            .wait_while(state, |s| {
                !s.stopping && s.pending.iter().any(|p| p.record.session == session)
            })
            .unwrap_or_else(PoisonError::into_inner);
        !state.pending.iter().any(|p| p.record.session == session)
    }

    pub fn shutdown(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stopping = true;
        self.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::Boot;

    #[test]
    fn a_boot_attempt_or_hibernation_is_not_proof_of_exit() {
        let boot = |host: &str, sequence, uptime| Boot {
            host: host.into(),
            sequence,
            uptime,
        };
        let old = boot("one", 7, 100);
        assert!(old.replaced_by(&boot("one", 8, 10)));
        for current in [
            boot("one", 8, 110),
            boot("one", 7, 110),
            boot("one", 7, 10),
            boot("two", 8, 10),
            boot("", 8, 10),
            boot("one", 0, 10),
        ] {
            assert!(!old.replaced_by(&current));
        }
        assert!(!boot("", 7, 100).replaced_by(&boot("", 8, 10)));
    }
}
