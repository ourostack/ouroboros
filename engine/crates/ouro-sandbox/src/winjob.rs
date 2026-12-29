//! A foreground command joins two jobs at creation. Only its owner holds the inner
//! kill-on-close job. A short-lived copy of the binary can query the outer job, so
//! it can confirm exit even when Windows is still cleaning up after a forced stop.

use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::{Clock, ForegroundScope, OsRng, SystemClock, random_hex};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};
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
    GetCurrentProcess, INFINITE, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
    WaitForSingleObject,
};

const OBSERVE: &str = "--observe-foreground-exit";
const READY: &str = "observing\n";
const EXITED: &str = "exited\n";

/// Only the record number of a positive kernel event, never log contents. A
/// missing, cleared or inaccessible channel cannot establish a fresh boot.
fn system_record(filter: &str) -> Option<u64> {
    use windows_sys::Win32::System::EventLog::*;
    struct Event(EVT_HANDLE);
    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: this guard owns exactly one successful Windows Event Log handle.
            #[allow(unsafe_code)]
            unsafe {
                EvtClose(self.0);
            }
        }
    }
    let owned = |h| if h == 0 { None } else { Some(Event(h)) };
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<_>>();
    let (channel, query, field) = (
        wide("System"),
        wide(filter),
        wide("Event/System/EventRecordID"),
    );
    // SAFETY: all strings are terminated and outlive their calls. Request exactly
    // one event and one typed value, checking the variant before reading its union.
    #[allow(unsafe_code)]
    unsafe {
        let result = owned(EvtQuery(
            0,
            channel.as_ptr(),
            query.as_ptr(),
            EvtQueryChannelPath | EvtQueryReverseDirection,
        ))?;
        let (mut event, mut n, mut used) = (0, 0, 0);
        if EvtNext(result.0, 1, &mut event, 0, 0, &mut n) == 0 || n != 1 {
            return None;
        }
        let event = owned(event)?;
        let context = owned(EvtCreateRenderContext(
            1,
            &field.as_ptr(),
            EvtRenderContextValues,
        ))?;
        let mut value = EVT_VARIANT::default();
        if EvtRender(
            context.0,
            event.0,
            EvtRenderEventValues,
            size_of::<EVT_VARIANT>() as u32,
            std::ptr::from_mut(&mut value).cast(),
            &mut used,
            &mut n,
        ) == 0
            || n != 1
            || value.Type != EvtVarTypeUInt64 as u32
        {
            return None;
        }
        Some(value.Anonymous.UInt64Val)
    }
}

fn startup_records() -> Option<(u64, u64)> {
    static START: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    *START.get_or_init(|| {
        let kernel = system_record("*[System[Provider[@Name='Microsoft-Windows-Kernel-General'] and EventID=12]]")?;
        let cold = system_record("*[System[Provider[@Name='Microsoft-Windows-Kernel-Boot'] and EventID=27] and EventData[Data[@Name='BootType']=0]]")?;
        Some((kernel,cold))
    })
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Boot {
    host: String,
    sequence: u32,
    uptime: u64,
    startup: Option<(u64, u64)>,
}

impl Boot {
    pub(crate) fn current(host: &str) -> Option<Self> {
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
                startup: startup_records(),
            })
        }
    }

    pub(crate) fn replaced_by(&self, now: &Self) -> bool {
        // A loader attempt is not a reboot. Require either reset interrupt time
        // or both a newer OS start and a full boot (not hibernation or hybrid start).
        let restarted =
            self.startup
                .zip(now.startup)
                .is_some_and(|((os, cold), (new_os, new_cold))| {
                    os != 0 && cold != 0 && new_os.min(new_cold) > os.max(cold)
                });
        !self.host.is_empty()
            && self.host == now.host
            && self.sequence != 0
            && now.sequence != 0
            && self.sequence != now.sequence
            && (restarted || (now.uptime != 0 && now.uptime < self.uptime))
    }
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Record {
    session: String,
    boot: Option<Boot>,
    owner: Option<String>,
    #[serde(default)]
    invocation: String,
}

fn owner() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| random_hex(&OsRng, 16))
}

pub(crate) struct Observer {
    child: Child,
    job: Job,
    registration: Registration,
    path: PathBuf,
    log: Arc<dyn TelemetrySink>,
}

impl Observer {
    pub(crate) fn start(
        scope: &ForegroundScope,
        job: Job,
        cancel: &ouro_core::CancelToken,
        deadline: Instant,
    ) -> io::Result<Self> {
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
        let invocation = random_hex(&OsRng, 16);
        let path = scope.directory.join(format!("{invocation}.job"));
        let mut staging = tempfile::NamedTempFile::new_in(&scope.directory)?;
        let file = staging.as_file_mut();
        let record = Record {
            session: scope.session.clone(),
            boot: Boot::current(&scope.host),
            owner: Some(owner().into()),
            invocation,
        };
        serde_json::to_writer(&mut *file, &record)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        let mut child = Command::new(std::env::current_exe()?)
            .arg(OBSERVE)
            .arg_handle(&query)?
            .stdin(Stdio::null())
            .stdout(Stdio::from_borrowed(file)?)
            .stderr(Stdio::null())
            .spawn()?;
        let _guard = match wait_until_ready(&mut child, staging.path(), cancel, deadline) {
            Ok(guard) => guard,
            Err(error) => {
                stop_observer(&mut child)?;
                return Err(error);
            }
        };
        // The suspended command cannot run until its complete record is visible.
        let file = staging.persist_noclobber(&path).map_err(|e| e.error)?;
        let registration = Registration::store(&path, &file, record)?;
        Ok(Self {
            child,
            job,
            registration,
            path,
            log: Arc::clone(&scope.log),
        })
    }

    pub(crate) fn finish(&mut self) -> io::Result<()> {
        // The observer is insurance against our death, not a dependency for
        // cancellation. Confirm the job ourselves if the observer hasn't finished.
        if self.child.try_wait()?.is_some_and(|exit| exit.success()) {
            return self.retire();
        }
        wait_for_members(self.job.as_handle().as_raw_handle())?;
        self.retire_and_stop()
    }

    pub(crate) fn abandon_before_resume(mut self) -> io::Result<()> {
        self.retire_and_stop()
    }

    fn retire_and_stop(&mut self) -> io::Result<()> {
        let retired = self.retire();
        stop_observer(&mut self.child)?;
        retired
    }

    fn retire(&mut self) -> io::Result<()> {
        let lock = records_lock(directory(&self.path)?)?;
        match lock.try_lock() {
            Ok(()) => {
                let warning = self.registration.retire(&self.path)?;
                drop(lock);
                if let Some(warning) = warning {
                    self.log.emit(warning);
                }
                Ok(())
            }
            // Receipt writes never change the header or remove a name. Let the
            // scanner finish the deletions rather than block cancellation on it.
            Err(TryLockError::WouldBlock) => self.registration.mark_retired(),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

fn stop_observer(child: &mut Child) -> io::Result<()> {
    // Windows denies ending a process that is already exiting, and we own this one, so a denial
    // can only mean that.
    if child.try_wait()?.is_none()
        && let Err(error) = child.kill()
        && error.kind() != io::ErrorKind::PermissionDenied
        && child.try_wait()?.is_none()
    {
        return Err(error);
    }
    Ok(())
}

fn wait_until_ready(
    child: &mut Child,
    path: &Path,
    cancel: &ouro_core::CancelToken,
    deadline: Instant,
) -> io::Result<File> {
    let lock = records_lock(directory(path)?)?;
    loop {
        if cancel.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "cancelled before foreground launch",
            ));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "foreground observer did not start within the command deadline",
            ));
        }
        if let Some(exit) = child.try_wait()? {
            return Err(io::Error::other(format!(
                "foreground observer exited before launch: {exit}"
            )));
        }
        if fs::read(path)?.ends_with(READY.as_bytes()) {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        std::thread::sleep(Duration::from_millis(5));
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
        let mut output = io::stdout().lock();
        // Only acknowledge readiness after the inherited handle has been
        // queried successfully. The command is still suspended at this point.
        if !members(job as HANDLE)?.is_empty() {
            output.write_all(READY.as_bytes())?;
            output.flush()?;
        }
        wait_for_members(job as HANDLE)?;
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

/// The pid and program name of each process in `job`, without the console host Windows itself
/// starts for one. A process that has just ended, or can't be asked, is left out.
pub(crate) fn named_members(job: &Job) -> io::Result<Vec<(u32, String)>> {
    let job = job.as_handle().as_raw_handle();
    let mut named = Vec::new();
    for id in members(job)? {
        let Ok(pid) = u32::try_from(id) else { continue };
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        // SAFETY: open for its name only, and own the handle until the block ends. The call
        // writes at most `len` units of the live buffer. Membership is confirmed on this handle,
        // so a recycled pid is never named.
        #[allow(unsafe_code)]
        let known = unsafe {
            let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if raw.is_null() {
                continue;
            }
            let _process = OwnedHandle::from_raw_handle(raw);
            let mut member = 0;
            IsProcessInJob(raw, job, &mut member) != 0
                && member != 0
                && QueryFullProcessImageNameW(raw, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len)
                    != 0
        };
        let path = String::from_utf16_lossy(&path[..len as usize]);
        let name = path.rsplit('\\').next().unwrap_or_default();
        if known && !name.eq_ignore_ascii_case("conhost.exe") {
            named.push((pid, name.to_owned()));
        }
    }
    Ok(named)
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

fn directory(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::Error::other("missing foreground directory"))
}

// Serialize publication and retirement with enumeration through load, across
// daemon processes. Never hold this file lock while waiting on a job or observer.
fn records_lock(dir: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("records.lock"))
}

/// Keep the registration open: a concurrent owner can retire the job and
/// unlink both names, but its durable receipt remains readable on this handle.
#[derive(Deserialize, Serialize)]
struct Registration {
    record: Record,
    identity: String,
    #[serde(skip)]
    saved: Option<File>,
}

impl Registration {
    fn store(path: &Path, file: &File, record: Record) -> io::Result<Self> {
        let mut staging = tempfile::NamedTempFile::new_in(directory(path)?)?;
        let mut registration = Self {
            record,
            identity: crate::winfile::facts(file)?.id_text(),
            saved: None,
        };
        serde_json::to_writer(staging.as_file_mut(), &registration)?;
        staging.as_file().sync_all()?;
        registration.saved = Some(
            staging
                .persist_noclobber(path.with_extension("pending"))
                .map_err(|e| e.error)?,
        );
        Ok(registration)
    }

    fn read(path: &Path) -> io::Result<Self> {
        let mut saved = File::options()
            .read(true)
            .write(true)
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path.with_extension("pending"))?;
        let mut text = String::new();
        io::BufRead::read_line(&mut io::BufReader::new(&mut saved), &mut text)?;
        let mut registration: Self = serde_json::from_str(&text)?;
        registration.saved = Some(saved);
        Ok(registration)
    }

    fn load(path: &Path) -> io::Result<Self> {
        let missing = match Self::read(path) {
            Ok(registration) => return Ok(registration),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        };
        // Older in-flight commands have only the observer's file. Pin its
        // identity durably on the first scan, before admitting any work.
        let mut file = File::open(path)?;
        let mut text = String::new();
        io::BufRead::read_line(&mut io::BufReader::new(&mut file), &mut text)?;
        let record: Record = serde_json::from_str(&text)?;
        if !missing || record.owner.as_deref() == Some(owner()) {
            // The header can identify the affected session, but a broken
            // registration cannot authenticate this file as its original proof.
            return Ok(Self {
                record,
                identity: String::new(),
                saved: None,
            });
        }
        Self::store(path, &file, record)
    }

    fn receipt(&self) -> String {
        format!("\nretired {} {}\n", self.record.invocation, self.identity)
    }

    fn retired(&mut self) -> io::Result<bool> {
        let header = serde_json::to_vec(&self)?;
        let receipt = self.receipt();
        let Some(saved) = self.saved.as_mut() else {
            return Ok(false);
        };
        saved.rewind()?;
        let mut bytes = Vec::new();
        saved.read_to_end(&mut bytes)?;
        let tail = bytes
            .strip_prefix(header.as_slice())
            .ok_or_else(|| io::Error::other("foreground registration changed"))?;
        Ok(tail == receipt.as_bytes())
    }

    fn mark_retired(&mut self) -> io::Result<()> {
        if !self.retired()? {
            let offset = serde_json::to_vec(&self)?.len() as u64;
            let receipt = self.receipt();
            let saved = self
                .saved
                .as_mut()
                .ok_or_else(|| io::Error::other("missing foreground registration"))?;
            // Overwrite any partial receipt, never the original registration.
            saved.seek(SeekFrom::Start(offset))?;
            saved.write_all(receipt.as_bytes())?;
            saved.set_len(offset + receipt.len() as u64)?;
            saved.sync_all()?;
        }
        Ok(())
    }

    fn retire(&mut self, path: &Path) -> io::Result<Option<TelemetryEvent>> {
        self.mark_retired()?;
        // Once the receipt is durable a sharing violation is housekeeping, not
        // uncertainty about exit. Keep the receipt for the next scan to retry.
        Ok(self.remove_files(path).err().map(|error| {
            TelemetryEvent::new(
                "sandbox",
                "foreground_cleanup_deferred",
                Level::Warn,
                SystemClock.now_ms(),
            )
            .attr("invocation", self.record.invocation.as_str())
            .attr("error", error.to_string())
            .attr("os_error", error.raw_os_error())
        }))
    }

    fn remove_files(&self, path: &Path) -> io::Result<()> {
        let saved = self
            .saved
            .as_ref()
            .ok_or_else(|| io::Error::other("missing foreground registration"))?;
        let registration_id = crate::winfile::facts(saved)?.id_text();
        for (name, identity) in [
            (path.to_owned(), &self.identity),
            (path.with_extension("pending"), &registration_id),
        ] {
            match crate::winfile::remove_matching(&name, |f| f.id_text() == *identity) {
                Ok(true) => {}
                Ok(false) => return Err(io::Error::other("foreground file identity changed")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

struct Pending {
    path: PathBuf,
    file: Option<File>,
    registration: Registration,
}

impl Pending {
    fn confirmed(&mut self, now: Option<&Boot>) -> io::Result<bool> {
        if self.registration.identity.is_empty() {
            let restored = Registration::load(&self.path)?;
            if restored.record != self.registration.record || restored.identity.is_empty() {
                return Ok(false);
            }
            self.registration = restored;
        }
        let id = &self.registration.record.invocation;
        if id.is_empty() || self.path.file_stem().and_then(|s| s.to_str()) != Some(id.as_str()) {
            return Ok(false);
        }
        if self.registration.retired()? {
            return Ok(true);
        }
        if self
            .registration
            .record
            .boot
            .as_ref()
            .zip(now)
            .is_some_and(|(old, new)| old.replaced_by(new))
        {
            return Ok(true);
        }
        if self.file.is_none() {
            let file = File::open(&self.path)?;
            if crate::winfile::facts(&file)?.id_text() != self.registration.identity {
                return Ok(false);
            }
            self.file = Some(file);
        }
        let Some(file) = self.file.as_mut() else {
            return Ok(false);
        };
        file.rewind()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let Some(end) = bytes.iter().position(|byte| *byte == b'\n') else {
            return Ok(false);
        };
        Ok(&bytes[end + 1..] == b"observing\nexited\n"
            && serde_json::from_slice::<Record>(&bytes[..end])? == self.registration.record)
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
    pub fn recheck(&self, dir: &Path, host: &str) -> io::Result<Vec<TelemetryEvent>> {
        self.recheck_at(dir, Boot::current(host).as_ref())
    }

    fn recheck_at(&self, dir: &Path, now: Option<&Boot>) -> io::Result<Vec<TelemetryEvent>> {
        let mut warnings = Vec::new();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Another live owner can still start a command after our first scan.
        fs::create_dir_all(dir)?;
        let lock = records_lock(dir)?;
        lock.lock()?;
        let pending = &mut state.pending;
        let mut paths = BTreeSet::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|s| s == "job" || s == "pending")
            {
                paths.insert(path.with_extension("job"));
            }
        }
        for path in paths {
            if pending.iter().any(|p| p.path == path) {
                continue;
            }
            let mut registration = Registration::load(&path)?;
            if registration.record.owner.as_deref() != Some(owner())
                || matches!(registration.retired(), Ok(true))
            {
                pending.push(Pending {
                    path,
                    file: None,
                    registration,
                });
            }
        }
        for index in (0..pending.len()).rev() {
            // A missing or unreadable proof keeps only its registered session
            // visibly in doubt. Other sessions must still be checked.
            if matches!(pending[index].confirmed(now), Ok(true)) {
                let entry = &mut pending[index];
                warnings.extend(entry.registration.retire(&entry.path)?);
                pending.swap_remove(index);
                self.changed.notify_all();
            }
        }
        if !pending.is_empty() {
            self.changed.notify_all();
        }
        Ok(warnings)
    }

    /// Park the existing recheck worker when idle. A late admission can discover
    /// an older owner's command after startup's last recheck.
    pub fn wait_for_pending(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = self
            .changed
            .wait_while(state, |s| !s.stopping && s.pending.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        !state.stopping
    }

    pub fn sessions(&self) -> BTreeSet<String> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .pending
            .iter()
            .map(|p| p.registration.record.session.clone())
            .collect()
    }

    pub fn wake_cancelled(&self) {
        let _state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.changed.notify_all();
    }

    pub fn wait(&self, session: &str, cancel: Option<&ouro_core::CancelToken>) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = self
            .changed
            .wait_while(state, |s| {
                !s.stopping
                    && !cancel.is_some_and(ouro_core::CancelToken::is_cancelled)
                    && s.pending
                        .iter()
                        .any(|p| p.registration.record.session == session)
            })
            .unwrap_or_else(PoisonError::into_inner);
        !state.stopping
            && !cancel.is_some_and(ouro_core::CancelToken::is_cancelled)
            && !state
                .pending
                .iter()
                .any(|p| p.registration.record.session == session)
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
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn windows_exit_must_match_the_registered_invocation_even_in_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("first.job");
        let pending = |id: &str| {
            format!(
                "{}\nobserving\n",
                serde_json::json!({"session":"one","invocation":id})
            )
        };
        fs::write(&path, pending("first")).unwrap();
        let holds = ForegroundExits::default();
        holds.recheck_at(dir.path(), None).unwrap();
        fs::write(&path, format!("{}exited\n", pending("second"))).unwrap();
        holds.recheck_at(dir.path(), None).unwrap();
        assert!(
            holds.sessions().contains("one"),
            "the other invocation completed, not this one"
        );
        let restarted = ForegroundExits::default();
        for wrong in [
            "{\"session\":\"other\",\"invocation\":\"first\"}\nobserving\nexited\n",
            "{\"session\":\"one\",\"invocation\":\"first\"}\nexited\n",
            "{\"session\":\"one\",\"invocation\":\"first\"}\nobserving\njunk\nexited\n",
        ] {
            fs::write(&path, wrong).unwrap();
            restarted.recheck_at(dir.path(), None).unwrap();
            assert!(restarted.sessions().contains("one"));
        }
        fs::write(&path, format!("{}exited\n", pending("first"))).unwrap();
        restarted.recheck_at(dir.path(), None).unwrap();
        assert!(restarted.sessions().is_empty());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn windows_retirement_survives_a_crash_between_the_two_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("first.job");
        fs::write(
            &path,
            "{\"session\":\"one\",\"invocation\":\"first\"}\nobserving\n",
        )
        .unwrap();
        let holds = ForegroundExits::default();
        holds.recheck_at(dir.path(), None).unwrap();
        let saved = Registration::read(&path).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(EXITED.as_bytes())
            .unwrap();
        let mut retiring = Pending {
            path: path.clone(),
            file: None,
            registration: saved,
        };
        assert!(retiring.confirmed(None).unwrap());
        retiring.registration.mark_retired().unwrap();
        fs::remove_file(&path).unwrap();
        for _ in 0..2 {
            let restarted = ForegroundExits::default();
            restarted.recheck_at(dir.path(), None).unwrap();
            assert!(
                restarted.sessions().is_empty(),
                "a confirmed retirement stayed in doubt"
            );
        }
        assert!(!path.with_extension("pending").exists());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn windows_concurrent_retirement_preserves_positive_proof_for_another_scanner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("first.job");
        let moved = dir.path().join("moved");
        fs::write(
            &path,
            "{\"session\":\"one\",\"invocation\":\"first\"}\nobserving\n",
        )
        .unwrap();
        let original = ForegroundExits::default();
        original.recheck_at(dir.path(), None).unwrap();
        fs::rename(&path, &moved).unwrap();
        let peer = ForegroundExits::default();
        peer.recheck_at(dir.path(), None).unwrap();
        assert!(peer.sessions().contains("one"));
        assert!(peer.wait("unrelated", None));
        fs::OpenOptions::new()
            .append(true)
            .open(moved)
            .unwrap()
            .write_all(EXITED.as_bytes())
            .unwrap();
        original.recheck_at(dir.path(), None).unwrap();
        assert!(!path.with_extension("pending").exists());
        peer.recheck_at(dir.path(), None).unwrap();
        assert!(peer.sessions().is_empty());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn windows_retiring_during_a_scan_does_not_fail_unrelated_admission() {
        let dir = tempfile::tempdir().unwrap();
        let pending = dir.path().join("held.job");
        fs::write(
            &pending,
            "{\"session\":\"waiting\",\"invocation\":\"held\"}\nobserving\n",
        )
        .unwrap();
        let scans = [ForegroundExits::default(), ForegroundExits::default()];
        let start = std::sync::Barrier::new(scans.len());
        for id in 0..16 {
            let rec = serde_json::json!({"session":"finished","invocation":id.to_string()});
            fs::write(
                dir.path().join(format!("{id}.job")),
                format!("{rec}\nobserving\nexited\n"),
            )
            .unwrap();
        }
        std::thread::scope(|scope| {
            for scan in &scans {
                scope.spawn(|| {
                    start.wait();
                    scan.recheck_at(dir.path(), None).unwrap();
                    assert_eq!(scan.sessions(), BTreeSet::from(["waiting".to_string()]));
                    assert!(scan.wait("unrelated", None));
                });
            }
        });
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn windows_stopping_an_observer_that_is_already_exiting_is_no_failure() {
        // Whether a killed process is still exiting at the next call is up to Windows, so try many.
        for _ in 0..200 {
            let mut child = Command::new("cmd")
                .args(["/D", "/C", "set /p input="])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            child.kill().unwrap();
            let stopped = stop_observer(&mut child);
            child.wait().unwrap();
            stopped.unwrap();
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn windows_observer_readiness_respects_command_cancellation_and_deadline() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("unready");
        fs::write(&path, b"").unwrap();
        let mut child = Command::new("cmd")
            .args(["/D", "/C", "set /p input="])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let cancel = ouro_core::CancelToken::new();
        let expired = wait_until_ready(&mut child, &path, &cancel, Instant::now()).unwrap_err();
        cancel.cancel();
        let stopped = wait_until_ready(
            &mut child,
            &path,
            &cancel,
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap_err();
        stop_observer(&mut child).unwrap();
        assert_eq!(expired.kind(), io::ErrorKind::TimedOut);
        assert_eq!(stopped.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn windows_stalled_observer_cannot_hold_cancellation_after_the_job_ends() {
        stalled_observer(false);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn windows_refused_launch_does_not_wait_for_a_concurrent_scan_or_stalled_observer() {
        stalled_observer(true);
    }

    #[allow(clippy::unwrap_used)]
    fn stalled_observer(refused: bool) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("held.job");
        let record = Record {
            session: "one".into(),
            invocation: "held".into(),
            owner: Some(owner().into()),
            boot: None,
        };
        fs::write(
            &path,
            format!("{}\nobserving\n", serde_json::to_string(&record).unwrap()),
        )
        .unwrap();
        let registration = Registration::store(&path, &File::open(&path).unwrap(), record).unwrap();
        let child = Command::new("powershell").current_dir(temp.path())
            .args(["-NoProfile","-NonInteractive","-Command",
                "$end = [DateTime]::UtcNow.AddSeconds(30); while (-not (Test-Path release) -and [DateTime]::UtcNow -lt $end) { Start-Sleep -Milliseconds 20 }"])
            .spawn().unwrap();
        let mut observer = Observer {
            child,
            job: Job::create().unwrap(),
            registration,
            path,
            log: Arc::new(ouro_core::telemetry::NullSink),
        };
        let (send, received) = std::sync::mpsc::channel();
        let scan = refused.then(|| {
            let scan = records_lock(temp.path()).unwrap();
            scan.lock().unwrap();
            scan
        });
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let result = if refused {
                    observer.abandon_before_resume()
                } else {
                    observer.finish()
                };
                send.send(result).unwrap();
            });
            let completed = received.recv_timeout(std::time::Duration::from_secs(5));
            drop(scan);
            fs::write(temp.path().join("release"), "go").unwrap();
            assert!(
                completed.is_ok(),
                "cleanup blocked on the observer or concurrent scan"
            );
            completed.unwrap().unwrap();
        });
        let after = ForegroundExits::default();
        after.recheck_at(temp.path(), None).unwrap();
        assert!(after.sessions().is_empty());
        assert!(!temp.path().join("held.pending").exists());
        assert!(!temp.path().join("held.job").exists());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn windows_replaced_proof_or_unreadable_registration_cannot_release_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.job");
        let data = "{\"session\":\"held\",\"invocation\":\"fixture\"}\nobserving\n";
        fs::write(&path, data).unwrap();
        let exits = ForegroundExits::default();
        exits.recheck_at(dir.path(), None).unwrap();
        fs::rename(&path, dir.path().join("original")).unwrap();
        fs::write(&path, format!("{data}exited\n")).unwrap();
        let restarted = ForegroundExits::default();
        restarted.recheck_at(dir.path(), None).unwrap();
        assert!(restarted.sessions().contains("held"));
        fs::write(path.with_extension("pending"), [0xff]).unwrap();
        let next = ForegroundExits::default();
        next.recheck_at(dir.path(), None).unwrap();
        assert!(next.sessions().contains("held"));
        assert!(next.wait("unrelated", None));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn windows_recheck_accepts_a_proven_cold_boot_even_after_longer_uptime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.job");
        let mut boot = Boot {
            host: "fixture".into(),
            sequence: 41,
            uptime: 100,
            startup: Some((15, 16)),
        };
        let record = serde_json::json!({"session":"one", "boot":boot, "invocation":"fixture"});
        fs::write(&path, format!("{record}\n")).unwrap();
        let exits = ForegroundExits::default();
        exits.recheck_at(dir.path(), None).unwrap();
        fs::rename(&path, dir.path().join("lost")).unwrap();
        let after = ForegroundExits::default();
        boot.sequence += 1;
        boot.uptime = 200;
        boot.startup = Some((25, 16));
        after.recheck_at(dir.path(), Some(&boot)).unwrap();
        assert!(after.sessions().contains("one"));
        boot.startup = Some((25, 26));
        after.recheck_at(dir.path(), Some(&boot)).unwrap();
        assert!(after.sessions().is_empty());
    }

    #[test]
    fn a_boot_attempt_or_hibernation_is_not_proof_of_exit() {
        let boot = |host: &str, sequence, uptime| Boot {
            host: host.into(),
            sequence,
            uptime,
            startup: Some((100, 99)),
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
        let mut later = boot("one", 8, 200);
        for evidence in [None, Some((101, 99)), Some((100, 101)), Some((1, 2))] {
            later.startup = evidence;
            assert!(!old.replaced_by(&later));
        }
        later.startup = Some((202, 201));
        assert!(old.replaced_by(&later));
        assert!(!boot("another", 7, 100).replaced_by(&later));
        assert!(!boot("one", 8, 100).replaced_by(&later));
    }
}
