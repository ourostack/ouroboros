//! windows-spawn handles ordinary commands, but does not expose SECURITY_CAPABILITIES.
//! Supply them at creation alongside the same kill-on-close and observation jobs.

use crate::appcontainer::{Bundle, RegistryRead, check, token};
use std::io::{self, PipeReader};
use std::mem::size_of_val;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::ptr::{null, null_mut};
use windows_spawn::Job;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::SystemServices::{SE_GROUP_ENABLED, SECURITY_DESCRIPTOR_REVISION};
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::System::WindowsProgramming::PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;

pub(super) struct Process {
    handle: OwnedHandle,
    pub(super) pid: u32,
}

impl Process {
    pub(super) fn wait(&self, ms: u32) -> io::Result<Option<ExitStatus>> {
        let handle = self.handle.as_raw_handle();
        // SAFETY: the process handle stays open across the wait and exit-code query.
        #[allow(unsafe_code)]
        unsafe {
            match WaitForSingleObject(handle, ms) {
                WAIT_TIMEOUT => Ok(None),
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    check(GetExitCodeProcess(handle, &mut code))?;
                    Ok(Some(ExitStatus::from_raw(code)))
                }
                _ => Err(io::Error::last_os_error()),
            }
        }
    }
}

pub(super) struct Suspended {
    process: Process,
    thread: OwnedHandle,
    bundle: Bundle,
    installation: Bundle,
    stdout: PipeReader,
    stderr: PipeReader,
}

impl AsHandle for Suspended {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        self.process.handle.as_handle()
    }
}

impl Suspended {
    pub(super) fn verify(&self) -> io::Result<()> {
        self.installation.verify()?;
        self.bundle.verify()
    }

    pub(super) fn resume(self) -> io::Result<(Process, PipeReader, PipeReader)> {
        // SAFETY: the primary thread is owned and suspended. On failure the caller drops
        // the job, which has contained this process since CreateProcessW.
        #[allow(unsafe_code)]
        if unsafe { ResumeThread(self.thread.as_raw_handle()) } != 1 {
            return Err(io::Error::other("could not resume the confined command"));
        }
        Ok((self.process, self.stdout, self.stderr))
    }
}

/// Win32 rejects TokenIsLessPrivilegedAppContainer on some builds. Check the defining
/// opt-out instead: an in-memory read grant to this package works, one to all apps does not.
fn verify_package_access(token: &OwnedHandle, expected: PSID) -> io::Result<()> {
    // SAFETY: the duplicate is for AccessCheck only. All SIDs and the two-ACE ACL live
    // through the call; these descriptors are never applied to any Windows object.
    #[allow(unsafe_code)]
    unsafe {
        let mut handle = null_mut();
        check(DuplicateToken(
            token.as_raw_handle(),
            SecurityIdentification,
            &mut handle,
        ))?;
        let identity = OwnedHandle::from_raw_handle(handle);
        let well_known = |kind| -> io::Result<_> {
            let mut sid = [0u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<u32>())];
            let mut size = size_of_val(&sid) as u32;
            check(CreateWellKnownSid(
                kind,
                null_mut(),
                sid.as_mut_ptr().cast(),
                &mut size,
            ))?;
            Ok(sid)
        };
        let mut system = well_known(WinLocalSystemSid)?;
        let mut everyone = well_known(WinWorldSid)?;
        let mut packages = well_known(WinBuiltinAnyPackageSid)?;
        let mut read = |package| -> io::Result<bool> {
            let mut buf = [0u32;
                (size_of::<ACL>()
                    + 2 * (size_of::<ACCESS_ALLOWED_ACE>() + SECURITY_MAX_SID_SIZE as usize))
                    .div_ceil(size_of::<u32>())];
            let acl = buf.as_mut_ptr().cast();
            check(InitializeAcl(acl, size_of_val(&buf) as u32, ACL_REVISION))?;
            for sid in [everyone.as_mut_ptr().cast(), package] {
                check(AddAccessAllowedAce(acl, ACL_REVISION, 1, sid))?;
            }
            let mut sd = SECURITY_DESCRIPTOR::default();
            let ptr = (&raw mut sd).cast();
            check(InitializeSecurityDescriptor(
                ptr,
                SECURITY_DESCRIPTOR_REVISION,
            ))?;
            check(SetSecurityDescriptorOwner(
                ptr,
                system.as_mut_ptr().cast(),
                0,
            ))?;
            check(SetSecurityDescriptorGroup(
                ptr,
                system.as_mut_ptr().cast(),
                0,
            ))?;
            check(SetSecurityDescriptorDacl(ptr, 1, acl, 0))?;
            let mapping = GENERIC_MAPPING {
                GenericRead: 1,
                GenericWrite: 2,
                GenericExecute: 4,
                GenericAll: 7,
            };
            let mut privileges = PRIVILEGE_SET::default();
            let mut len = size_of_val(&privileges) as u32;
            let (mut granted, mut allowed) = (0, 0);
            check(AccessCheck(
                ptr,
                identity.as_raw_handle(),
                1,
                &mapping,
                &mut privileges,
                &mut len,
                &mut granted,
                &mut allowed,
            ))?;
            Ok(allowed != 0)
        };
        if !read(expected)? || read(packages.as_mut_ptr().cast())? {
            return Err(io::Error::other(
                "Windows did not isolate access to this package",
            ));
        }
    }
    Ok(())
}

fn verify_token(
    process: &OwnedHandle,
    expected: PSID,
    bundle_capability: PSID,
    registry: Option<&RegistryRead>,
) -> io::Result<()> {
    let token = token(process.as_raw_handle(), TOKEN_QUERY | TOKEN_DUPLICATE)?;
    // SAFETY: scalar flags and counts use DWORD storage; the SID query needs pointer
    // alignment and space for the largest SID. Its pointer is used only inside that buffer.
    #[allow(unsafe_code)]
    unsafe {
        let get = |class, ptr, len| {
            let mut used = 0;
            check(GetTokenInformation(
                token.as_raw_handle(),
                class,
                ptr,
                len,
                &mut used,
            ))
            .map_err(|e| io::Error::other(format!("token information class {class}: {e}")))
        };
        let mut confined = 0u32;
        get(
            TokenIsAppContainer,
            (&raw mut confined).cast(),
            size_of_val(&confined) as u32,
        )?;
        let mut caps = [0usize;
            (size_of::<TOKEN_GROUPS>()
                + size_of::<SID_AND_ATTRIBUTES>()
                + 2 * SECURITY_MAX_SID_SIZE as usize)
                .div_ceil(size_of::<usize>())];
        get(
            TokenCapabilities,
            caps.as_mut_ptr().cast(),
            size_of_val(&caps) as u32,
        )?;
        let caps = &*caps.as_ptr().cast::<TOKEN_GROUPS>();
        let wanted: Vec<_> = std::iter::once(bundle_capability)
            .chain(registry.map(RegistryRead::sid))
            .collect();
        let correct_capabilities = caps.GroupCount as usize == wanted.len()
            && wanted.iter().all(|expected| {
                (0..caps.GroupCount as usize)
                    .filter(|i| {
                        let group = *caps.Groups.as_ptr().add(*i);
                        !group.Sid.is_null()
                            && group.Attributes & SE_GROUP_ENABLED as u32 != 0
                            && EqualSid(group.Sid, *expected) != 0
                    })
                    .count()
                    == 1
            });
        let mut buf = [0usize; 1 + (SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>())];
        get(
            TokenAppContainerSid,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
        )?;
        let sid = (*buf.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>()).TokenAppContainer;
        if confined == 0 || !correct_capabilities || sid.is_null() || EqualSid(sid, expected) == 0 {
            return Err(io::Error::other(
                "Windows did not give the command the requested confined token",
            ));
        }
    }
    verify_package_access(&token, expected)
}

struct Attributes(Vec<usize>);

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: only an initialized attribute list is put in this guard.
        #[allow(unsafe_code)]
        unsafe {
            DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast());
        }
    }
}

fn system_directory() -> io::Result<String> {
    let mut buf = [0; MAX_PATH as usize];
    // SAFETY: the buffer holds exactly the supplied number of wide characters.
    #[allow(unsafe_code)]
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return Err(io::Error::other(
            "cannot resolve the Windows system directory",
        ));
    }
    String::from_utf16(&buf[..n]).map_err(io::Error::other)
}

pub(super) fn create(
    command: &Command,
    job: &Job,
    observation: Option<&Job>,
) -> io::Result<Suspended> {
    let cwd = command
        .get_current_dir()
        .ok_or_else(|| io::Error::other("missing bundle"))?;
    let installation = Bundle::open(cwd, false)?;
    installation.verify()?;
    let profile = command
        .get_envs()
        .find(|(key, _)| *key == "OURO_WINDOWS_PROFILE")
        .and_then(|(_, value)| value.and_then(|v| v.to_str()))
        .ok_or_else(|| io::Error::other("missing trusted Windows chat profile"))?;
    let bundle = installation.chat(profile)?;
    let system = system_directory()?;
    let windows = Path::new(&system)
        .parent()
        .and_then(Path::to_str)
        .ok_or_else(|| io::Error::other("missing Windows directory"))?;
    let shell = format!(r"{system}\cmd.exe");
    let text = command
        .get_args()
        .next()
        .and_then(|s| s.to_str())
        .ok_or_else(|| io::Error::other("expected cmd command text"))?;
    // LPAC can run a system utility but may deny cmd permission to spawn it. For a
    // simple invocation, start that utility itself with the same verified token and jobs.
    // Leave quoting, expansion, redirection and compound commands to cmd.
    let (word, args) = text.split_once(' ').unwrap_or((text, ""));
    let utility = match word.to_ascii_lowercase().as_str() {
        "hostname" | "hostname.exe" => Some("hostname.exe"),
        "curl" | "curl.exe" => Some("curl.exe"),
        _ => None,
    };
    let (program, arguments) = match utility {
        Some(exe)
            if !args.contains(['"', '%', '!', '<', '>', '&', '|', '^', '(', ')', '\r', '\n']) =>
        {
            (format!(r"{system}\{exe}"), args.to_owned())
        }
        _ => (shell.clone(), format!(r#"/d /s /c "{text}""#)),
    };
    let application: Vec<_> = program.encode_utf16().chain([0]).collect();
    let mut line: Vec<_> = format!(r#""{program}" {arguments}"#)
        .encode_utf16()
        .chain([0])
        .collect();
    let pwd = cwd
        .to_str()
        .ok_or_else(|| io::Error::other("bundle path is not valid Unicode"))?;
    let cwd: Vec<_> = cwd.as_os_str().encode_wide().chain([0]).collect();
    // Userenv needs the account's profile paths to redirect LOCALAPPDATA, TEMP and TMP
    // into the AppContainer. Never inherit the daemon's environment or its search path.
    let location = |key: &str| {
        std::env::var(key)
            .ok()
            .filter(|v| Path::new(v).is_absolute())
            .ok_or_else(|| {
                io::Error::other(format!("Windows account lacks an absolute {key} path"))
            })
    };
    let local = location("LOCALAPPDATA")?;
    let profile = location("USERPROFILE")?;
    let mut env =
        format!("ComSpec={shell}\0LOCALAPPDATA={local}\0NoDefaultCurrentDirectoryInExePath=1\0");
    for (key, value) in command.get_envs() {
        if key == "OURO_SESSION_ID"
            && let Some(value) = value.and_then(|v| v.to_str())
        {
            env.push_str(&format!("OURO_SESSION_ID={value}\0"));
        }
    }
    env.push_str(&format!(
        "PATH={system}\0PWD={pwd}\0SystemRoot={windows}\0TEMP={local}\\Temp\0TMP={local}\\Temp\0USERPROFILE={profile}\0windir={windows}\0\0"
    ));
    let env: Vec<_> = env.encode_utf16().collect();
    let (stdin, eof) = io::pipe()?;
    drop(eof);
    let (stdout, out) = io::pipe()?;
    let (stderr, err) = io::pipe()?;
    let handles = [
        stdin.as_raw_handle(),
        out.as_raw_handle(),
        err.as_raw_handle(),
    ];
    let jobs: Vec<_> = observation
        .into_iter()
        .chain([job])
        .map(|j| j.as_handle().as_raw_handle())
        .collect();
    let registry = (program != shell).then(RegistryRead::new).transpose()?;
    let mut capabilities: Vec<_> = std::iter::once(bundle.capability())
        .chain(registry.as_ref().map(RegistryRead::sid))
        .map(|sid| SID_AND_ATTRIBUTES {
            Sid: sid,
            Attributes: SE_GROUP_ENABLED as u32,
        })
        .collect();
    let security = SECURITY_CAPABILITIES {
        AppContainerSid: bundle.sid(),
        CapabilityCount: capabilities.len() as u32,
        Capabilities: capabilities.as_mut_ptr(),
        ..Default::default()
    };
    let lpac = PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
    let attributes = [
        (
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
            (&raw const security).cast(),
            size_of_val(&security),
        ),
        (
            PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
            (&raw const lpac).cast(),
            size_of_val(&lpac),
        ),
        (
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            handles.as_ptr().cast(),
            size_of_val(&handles),
        ),
        (
            PROC_THREAD_ATTRIBUTE_JOB_LIST,
            jobs.as_ptr().cast(),
            size_of_val(jobs.as_slice()),
        ),
    ];
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: keep the aligned list and all borrowed attribute values alive through creation.
    // Only the three child pipe ends are inherited. The command line is writable; both
    // returned handles transfer to OwnedHandle exactly once after successful creation.
    #[allow(unsafe_code)]
    let (process, thread) = unsafe {
        for handle in handles {
            check(SetHandleInformation(
                handle,
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            ))?;
        }
        let count = attributes.len() as u32;
        let mut size = 0;
        InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size);
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        check(InitializeProcThreadAttributeList(list, count, 0, &mut size))?;
        let _list = Attributes(storage);
        for (key, value, bytes) in attributes {
            check(UpdateProcThreadAttribute(
                list,
                0,
                key as usize,
                value,
                bytes,
                null_mut(),
                null(),
            ))?;
        }
        let startup = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: size_of::<STARTUPINFOEXW>() as u32,
                dwFlags: STARTF_USESTDHANDLES,
                hStdInput: handles[0],
                hStdOutput: handles[1],
                hStdError: handles[2],
                ..Default::default()
            },
            lpAttributeList: list,
        };
        check(CreateProcessW(
            application.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_SUSPENDED
                | CREATE_NO_WINDOW
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT,
            env.as_ptr().cast(),
            cwd.as_ptr(),
            &startup.StartupInfo,
            &mut info,
        ))
        .map_err(|e| io::Error::other(format!("CreateProcessW for the AppContainer: {e}")))?;
        (
            OwnedHandle::from_raw_handle(info.hProcess),
            OwnedHandle::from_raw_handle(info.hThread),
        )
    };
    verify_token(&process, bundle.sid(), bundle.capability(), registry.as_ref())
        .map_err(|e| io::Error::other(format!("checking the AppContainer token: {e}")))?;
    Ok(Suspended {
        process: Process {
            handle: process,
            pid: info.dwProcessId,
        },
        thread,
        bundle,
        installation,
        stdout,
        stderr,
    })
}

#[cfg(test)]
#[test]
#[ignore = "uses only disposable AppContainers on the isolated Windows CI runner"]
#[allow(clippy::unwrap_used)]
fn windows_shell_token_rejects_parent_wrong_and_extra_capabilities() {
    use crate::appcontainer::{install_windows_shell, uninstall_windows_shell};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("synthetic token.ouro");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("agent.json"), "{}").unwrap();
    install_windows_shell(&root).unwrap();
    let result = std::panic::catch_unwind(|| {
        let parent = Bundle::open(&root, false).unwrap();
        let job = Job::create().unwrap();
        job.set_kill_on_close(true).unwrap();
        let mut command = Command::new("cmd");
        command
            .current_dir(&root)
            .arg("echo synthetic")
            .env("OURO_WINDOWS_PROFILE", "synthetic-chat");
        let child = create(&command, &job, None).unwrap();
        assert!(
            verify_token(
                &child.process.handle,
                parent.sid(),
                parent.capability(),
                None
            )
            .is_err()
        );
        let wrong = RegistryRead::named("Ouro.synthetic.wrong").unwrap();
        assert!(
            verify_token(
                &child.process.handle,
                child.bundle.sid(),
                wrong.sid(),
                None
            )
            .is_err()
        );
        let registry = RegistryRead::new().unwrap();
        assert!(
            verify_token(
                &child.process.handle,
                child.bundle.sid(),
                parent.capability(),
                Some(&registry)
            )
            .is_err()
        );
        drop(job);
        assert!(child.process.wait(5000).unwrap().is_some());
        drop(child);
        let job = Job::create().unwrap();
        job.set_kill_on_close(true).unwrap();
        let mut command = Command::new("cmd");
        command
            .current_dir(&root)
            .arg("hostname")
            .env("OURO_WINDOWS_PROFILE", "synthetic-chat");
        let child = create(&command, &job, None).unwrap();
        assert!(
            verify_token(
                &child.process.handle,
                child.bundle.sid(),
                parent.capability(),
                None
            )
            .is_err()
        );
        drop(job);
        assert!(child.process.wait(5000).unwrap().is_some());
        drop(child);
    });
    uninstall_windows_shell(&root).unwrap();
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}
