//! One account and one real bundle directory identify a Windows shell installation. The
//! non-inheriting entry lets cmd use the directory as its cwd, never list it or open its files.

use crate::winfile::{WindowsFile, facts};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::mem::size_of_val;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::NetworkManagement::WindowsFirewall::NetworkIsolationGetAppContainerConfig;
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::Isolation::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapFree};
use windows_sys::Win32::System::SystemServices::{
    ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE, SECURITY_DESCRIPTOR_REVISION,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const ACCESS: u32 = FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;

#[derive(Debug, serde::Serialize)]
pub struct WindowsShellStatus {
    pub name: String,
    pub profile: bool,
    pub entry: bool,
}

pub(crate) struct Sid(PSID);

impl Drop for Sid {
    fn drop(&mut self) {
        // SAFETY: owned output of a successful Userenv SID allocation.
        #[allow(unsafe_code)]
        unsafe {
            FreeSid(self.0);
        }
    }
}

struct Local(HLOCAL);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: owned LocalAlloc output from the Windows security APIs.
        #[allow(unsafe_code)]
        unsafe {
            LocalFree(self.0);
        }
    }
}

/// Winsock must read its provider catalog to initialize. Request no network capabilities,
/// and make no change to the profile, machine policy or registry permissions.
pub(super) struct RegistryRead(Local);

impl RegistryRead {
    pub(super) fn new() -> io::Result<Self> {
        Self::named("registryRead")
    }

    pub(super) fn named(name: &str) -> io::Result<Self> {
        let name: Vec<_> = name.encode_utf16().chain([0]).collect();
        let (mut groups, mut caps) = (null_mut(), null_mut());
        let (mut n_groups, mut n_caps) = (0, 0);
        // SAFETY: the API returns two arrays of individually LocalAlloc'ed SIDs. Keep
        // the sole capability, freeing the service groups and both arrays on every path.
        #[allow(unsafe_code)]
        unsafe {
            check(DeriveCapabilitySidsFromName(
                name.as_ptr(),
                &mut groups,
                &mut n_groups,
                &mut caps,
                &mut n_caps,
            ))?;
            let (_groups, _caps) = (Local(groups.cast()), Local(caps.cast()));
            for i in 0..n_groups {
                drop(Local(*groups.add(i as usize)));
            }
            if n_caps != 1 {
                for i in 0..n_caps {
                    drop(Local(*caps.add(i as usize)));
                }
                return Err(io::Error::other(
                    "expected one Windows named capability",
                ));
            }
            Ok(Self(Local(*caps)))
        }
    }

    pub(super) fn sid(&self) -> PSID {
        self.0.0
    }
}

pub(super) fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn result(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

fn profile_result(hr: i32) -> io::Result<()> {
    if hr < 0 {
        Err(io::Error::other(format!(
            "AppContainer profile: HRESULT {hr:#x}"
        )))
    } else {
        Ok(())
    }
}

pub(super) fn token(process: HANDLE, access: TOKEN_ACCESS_MASK) -> io::Result<OwnedHandle> {
    let mut raw = null_mut();
    // SAFETY: OpenProcessToken writes one owned handle on success.
    #[allow(unsafe_code)]
    unsafe {
        check(OpenProcessToken(process, access, &mut raw))?;
        Ok(OwnedHandle::from_raw_handle(raw))
    }
}

fn name(id: WindowsFile) -> io::Result<String> {
    // SAFETY: aligned storage for TOKEN_USER and the largest Windows SID. The referenced
    // user SID is borrowed only while that buffer is live.
    #[allow(unsafe_code)]
    unsafe {
        let token = token(GetCurrentProcess(), TOKEN_QUERY)?;
        let mut buf = [0usize;
            (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>())];
        let mut n = 0;
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut n,
        ))?;
        let user = (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let bytes = std::slice::from_raw_parts(user.cast::<u8>(), GetLengthSid(user) as usize);
        let digest = Sha256::new()
            .chain_update(bytes)
            .chain_update(id.id_text())
            .finalize();
        // Userenv limits monikers to 64 characters, including the publisher prefix.
        Ok(format!("Ouro.{}", &format!("{digest:x}")[..59]))
    }
}

pub(super) struct Bundle {
    file: File,
    root: PathBuf,
    name: String,
    moniker: Vec<u16>,
    sid: Sid,
    capability: RegistryRead,
}

impl Bundle {
    pub(super) fn open(root: &Path, change: bool) -> io::Result<Self> {
        let path = real_directory(root)?;
        if path.extension().is_none_or(|s| s != "ouro") || !path.join("agent.json").is_file() {
            return Err(io::Error::other(
                "expected a real .ouro bundle with agent.json",
            ));
        }
        let file = File::options()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES | if change { WRITE_DAC } else { 0 })
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("bundle is not a plain directory"));
        }
        let name = name(facts(&file)?)?;
        let moniker: Vec<_> = name.encode_utf16().chain([0]).collect();
        let mut sid = null_mut();
        // SAFETY: terminated name and writable output; this derives an identity, not a profile.
        #[allow(unsafe_code)]
        unsafe {
            profile_result(DeriveAppContainerSidFromAppContainerName(
                moniker.as_ptr(),
                &mut sid,
            ))?;
        }
        let capability = RegistryRead::named(&name)?;
        Ok(Self {
            file,
            root: path,
            name,
            moniker,
            sid: Sid(sid),
            capability,
        })
    }

    pub(super) fn sid(&self) -> PSID {
        self.sid.0
    }

    pub(super) fn capability(&self) -> PSID {
        self.capability.sid()
    }

    fn lock(&self) -> io::Result<File> {
        let file = File::options()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.root.join("agent.json"))?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("bundle manifest is not a plain file"));
        }
        file.lock()?;
        Ok(file)
    }

    fn chat_prefix(&self) -> String {
        format!("{}.", &self.name[..29])
    }

    fn with_name(&self, name: String) -> io::Result<Self> {
        let mut chat = Self::open(&self.root, false)?;
        let moniker: Vec<_> = name.encode_utf16().chain([0]).collect();
        let mut sid = null_mut();
        // SAFETY: derive only the supplied, terminated installation-owned moniker.
        #[allow(unsafe_code)]
        unsafe {
            profile_result(DeriveAppContainerSidFromAppContainerName(
                moniker.as_ptr(),
                &mut sid,
            ))?;
        }
        chat.name = name;
        chat.moniker = moniker;
        chat.sid = Sid(sid);
        Ok(chat)
    }

    pub(super) fn chat(&self, profile: &str) -> io::Result<Self> {
        if profile.is_empty() {
            return Err(io::Error::other("missing trusted Windows chat profile"));
        }
        let digest = format!("{:x}", Sha256::digest(profile.as_bytes()));
        let chat = self.with_name(format!("{}{}", self.chat_prefix(), &digest[..32]))?;
        let _lock = self.lock()?;
        self.verify()?;
        let records = self.root.join(".windows-shell-chats");
        match std::fs::create_dir(&records) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        real_directory(&records)?;
        let record = records.join(&chat.name);
        // Record the intent before Userenv creates anything. A crash or failed creation
        // leaves a retriable uninstall record, not an untracked account resource.
        match File::options().write(true).create_new(true).open(&record) {
            Ok(file) => file.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let meta = record.symlink_metadata()?;
                if !meta.is_file()
                    || meta.len() != 0
                    || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                {
                    return Err(io::Error::other("unexpected Windows chat profile record"));
                }
            }
            Err(e) => return Err(e),
        }
        if !chat.profile()? {
            chat.set_profile(true)?;
        }
        chat.verify()?;
        Ok(chat)
    }

    fn remove_chats(&self) -> io::Result<()> {
        let records = self.root.join(".windows-shell-chats");
        match records.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        real_directory(&records)?;
        let prefix = self.chat_prefix();
        for record in std::fs::read_dir(&records)? {
            let record = record?;
            let name = record.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| io::Error::other("invalid Windows chat profile record"))?;
            let suffix = name.strip_prefix(&prefix).unwrap_or_default();
            let meta = record.path().symlink_metadata()?;
            if suffix.len() != 32
                || !suffix
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                || !meta.is_file()
                || meta.len() != 0
                || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            {
                return Err(io::Error::other(
                    "unexpected Windows chat profile record; left unchanged",
                ));
            }
            let chat = self.with_name(name.into())?;
            chat.set_profile(false)?;
            if chat.profile()? {
                return Err(io::Error::other("Windows chat profile was not removed"));
            }
            std::fs::remove_file(record.path())?;
        }
        std::fs::remove_dir(records)
    }

    fn profile(&self) -> io::Result<bool> {
        let mut text = null_mut();
        let mut path = null_mut();
        // SAFETY: the SID and its Windows-allocated, nul-terminated string remain live for
        // Userenv. Copy its returned path before releasing the COM allocation.
        #[allow(unsafe_code)]
        unsafe {
            check(ConvertSidToStringSidW(self.sid(), &mut text))?;
            let _text = Local(text.cast());
            let hr = GetAppContainerFolderPath(text, &mut path);
            if matches!(hr as u32, 0x80070002 | 0x80070003 | 0x80070490) {
                return Ok(false);
            }
            profile_result(hr)?;
            if path.is_null() {
                return Err(io::Error::other("Windows returned no profile path"));
            }
            let mut len = 0;
            while *path.add(len) != 0 {
                len += 1;
            }
            let folder = PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(path, len)));
            CoTaskMemFree(path.cast());
            match folder.symlink_metadata() {
                Ok(m) => Ok(m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e),
            }
        }
    }

    fn set_profile(&self, install: bool) -> io::Result<()> {
        let name = self.moniker.as_ptr();
        // SAFETY: all strings are terminated. Request no capabilities and own only the SID
        // returned from a successful creation. Deletion is scoped to this account and name.
        #[allow(unsafe_code)]
        unsafe {
            if !install {
                return profile_result(DeleteAppContainerProfile(name));
            }
            let mut sid = null_mut();
            profile_result(CreateAppContainerProfile(
                name,
                name,
                name,
                null(),
                0,
                &mut sid,
            ))?;
            drop(Sid(sid));
        }
        Ok(())
    }

    fn entry(&self, wanted: Option<bool>) -> io::Result<bool> {
        self.entry_for(self.capability(), wanted)
    }

    fn entry_for(&self, identity: PSID, wanted: Option<bool>) -> io::Result<bool> {
        let handle = self.file.as_raw_handle();
        // SAFETY: keep the raw, aligned self-relative descriptor alive while reading its
        // DACL. Copy existing entries byte-for-byte, including their inheritance flags.
        #[allow(unsafe_code)]
        unsafe {
            let mut len = 0;
            GetKernelObjectSecurity(handle, DACL_SECURITY_INFORMATION, null_mut(), 0, &mut len);
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut storage = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
            let sd = storage.as_mut_ptr().cast();
            check(GetKernelObjectSecurity(
                handle,
                DACL_SECURITY_INFORMATION,
                sd,
                len,
                &mut len,
            ))?;
            let (mut has_acl, mut acl, mut defaulted) = (0, null_mut(), 0);
            check(GetSecurityDescriptorDacl(
                sd,
                &mut has_acl,
                &mut acl,
                &mut defaulted,
            ))?;
            if has_acl == 0 || acl.is_null() || IsValidAcl(acl) == 0 {
                return Err(io::Error::other("bundle lacks a valid DACL"));
            }
            let mut present = false;
            let mut others = Vec::new();
            for index in 0..u32::from((*acl).AceCount) {
                let mut raw = null_mut();
                check(GetAce(acl, index, &mut raw))?;
                let kind = u32::from((*raw.cast::<ACE_HEADER>()).AceType);
                if !matches!(kind, ACCESS_ALLOWED_ACE_TYPE | ACCESS_DENIED_ACE_TYPE) {
                    return Err(io::Error::other("unsupported bundle access entry"));
                }
                let ace = raw.cast::<ACCESS_ALLOWED_ACE>();
                let sid = (&raw mut (*ace).SidStart).cast();
                if EqualSid(sid, identity) == 0 {
                    others.push((raw, (*ace).Header));
                    continue;
                }
                if present
                    || kind != ACCESS_ALLOWED_ACE_TYPE
                    || (*ace).Header.AceFlags != 0
                    || (*ace).Mask != ACCESS
                {
                    return Err(io::Error::other(
                        "unexpected or inheritable AppContainer entry on bundle; left unchanged",
                    ));
                }
                present = true;
            }
            let Some(add) = wanted.filter(|v| *v != present) else {
                return Ok(present);
            };
            let revision = u32::from((*acl).AclRevision);
            let extra = if add {
                std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart)
                    + GetLengthSid(identity) as usize
            } else {
                0
            };
            let bytes = usize::from((*acl).AclSize) + extra;
            let mut updated = vec![0u32; bytes.div_ceil(size_of::<u32>())];
            let new_acl = updated.as_mut_ptr().cast();
            check(InitializeAcl(new_acl, bytes as u32, revision))?;
            let mut insert = add;
            for (raw, header) in others {
                if insert && u32::from(header.AceFlags) & INHERITED_ACE != 0 {
                    check(AddAccessAllowedAce(new_acl, revision, ACCESS, identity))?;
                    insert = false;
                }
                check(AddAce(
                    new_acl,
                    revision,
                    u32::MAX,
                    raw,
                    u32::from(header.AceSize),
                ))?;
            }
            if insert {
                check(AddAccessAllowedAce(new_acl, revision, ACCESS, identity))?;
            }
            let mut descriptor = SECURITY_DESCRIPTOR::default();
            let ptr = (&raw mut descriptor).cast();
            check(InitializeSecurityDescriptor(
                ptr,
                SECURITY_DESCRIPTOR_REVISION,
            ))?;
            let (mut control, mut revision) = (0, 0);
            check(GetSecurityDescriptorControl(
                sd,
                &mut control,
                &mut revision,
            ))?;
            check(SetSecurityDescriptorDacl(ptr, 1, new_acl, defaulted))?;
            // Preserve how NTFS treats every other entry, including inherited and
            // protected entries. A fresh descriptor otherwise resets that policy.
            let inheritance = SE_DACL_PROTECTED | SE_DACL_AUTO_INHERITED | SE_DACL_AUTO_INHERIT_REQ;
            if control & SE_DACL_AUTO_INHERITED != 0 {
                control |= SE_DACL_AUTO_INHERIT_REQ;
            }
            check(SetSecurityDescriptorControl(
                ptr,
                inheritance,
                control & inheritance,
            ))?;
            // Unlike SetSecurityInfo, this does not propagate inherited rights down the tree.
            check(SetKernelObjectSecurity(
                handle,
                DACL_SECURITY_INFORMATION,
                ptr,
            ))?;
            Ok(add)
        }
    }

    fn status(&self) -> io::Result<WindowsShellStatus> {
        Ok(WindowsShellStatus {
            name: self.name.clone(),
            profile: self.profile()?,
            entry: self.entry(None)?,
        })
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        let status = self.status()?;
        if !status.profile || !status.entry {
            return Err(io::Error::other(format!(
                "AppContainer profile present: {}; bundle access entry present: {}. Run `ouro-v2 doctor --bundle <path> --windows-shell install`",
                status.profile, status.entry
            )));
        }
        let mut count = 0;
        let mut exemptions = null_mut();
        // SAFETY: Windows returns `count` entries and owns neither the array nor their SIDs
        // after success. NetworkIsolationGetAppContainerConfig specifies the process heap.
        #[allow(unsafe_code)]
        unsafe {
            result(NetworkIsolationGetAppContainerConfig(
                &mut count,
                &mut exemptions,
            ))?;
            let mut exempt = false;
            let heap = GetProcessHeap();
            for i in 0..count {
                let sid = (*exemptions.add(i as usize)).Sid;
                exempt |= EqualSid(sid, self.sid()) != 0;
                HeapFree(heap, 0, sid);
            }
            if !exemptions.is_null() {
                HeapFree(heap, 0, exemptions.cast());
            }
            if exempt {
                return Err(io::Error::other(
                    "Windows Firewall permits loopback for this AppContainer",
                ));
            }
        }
        Ok(())
    }
}

/// Expand DOS aliases such as RUNNER~1 before comparing with the resolved path. Resolving
/// the input first would also accept junctions and symlinks.
pub(super) fn real_directory(root: &Path) -> io::Result<PathBuf> {
    let mut short: Vec<_> = root.as_os_str().encode_wide().collect();
    if short.contains(&0) || !root.is_absolute() {
        return Err(io::Error::other("expected an absolute Windows bundle path"));
    }
    short.push(0);
    // SAFETY: the first call returns the buffer size including the terminator. The
    // second returns the length without it, or a new required size if the name changed.
    #[allow(unsafe_code)]
    let long = unsafe {
        let size = GetLongPathNameW(short.as_ptr(), null_mut(), 0);
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u16; size as usize];
        let n = GetLongPathNameW(short.as_ptr(), buf.as_mut_ptr(), size);
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n >= size {
            return Err(io::Error::other("bundle path changed while opening it"));
        }
        PathBuf::from(OsString::from_wide(&buf[..n as usize]))
    };
    crate::paths::still_real(&long).map_err(io::Error::other)
}

pub fn windows_shell_status(root: &Path) -> io::Result<WindowsShellStatus> {
    Bundle::open(root, false)?.status()
}

pub fn install_windows_shell(root: &Path) -> io::Result<WindowsShellStatus> {
    let bundle = Bundle::open(root, true)?;
    let _lock = bundle.lock()?;
    let before = bundle.status()?;
    if !before.profile {
        bundle.set_profile(true)?;
    }
    let install = || {
        bundle.entry(Some(true))?;
        bundle.verify()?;
        bundle.status()
    };
    install().map_err(|error| {
        let rollback = || -> io::Result<()> {
            if !before.entry {
                bundle.entry(Some(false))?;
            }
            if !before.profile {
                bundle.set_profile(false)?;
            }
            Ok(())
        };
        match rollback() {
            Ok(()) => error,
            Err(e) => io::Error::other(format!("{error}; rollback failed: {e}")),
        }
    })
}

pub fn uninstall_windows_shell(root: &Path) -> io::Result<WindowsShellStatus> {
    let bundle = Bundle::open(root, true)?;
    let _lock = bundle.lock()?;
    bundle.remove_chats()?;
    bundle.entry(Some(false))?;
    // An installation from the original launcher used the parent package SID.
    // Remove only its exact, non-inheriting traversal entry during uninstall.
    bundle.entry_for(bundle.sid(), Some(false))?;
    // Userenv also removes registry storage when the directory has gone. Deleting an
    // absent profile succeeds.
    bundle.set_profile(false)?;
    let after = bundle.status()?;
    if after.profile || after.entry {
        return Err(io::Error::other(
            "Windows shell uninstall did not remove both prerequisites",
        ));
    }
    Ok(after)
}

#[test]
#[ignore = "changes a disposable AppContainer profile on the Windows CI runner"]
#[allow(clippy::unwrap_used)]
fn windows_shell_revoking_either_prerequisite_stops_an_existing_sandbox() {
    use crate::{CommandSpec, Sandbox, SandboxError, SandboxSpec};
    use ouro_core::CancelToken;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("fixture-\u{00e9}.ouro");
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(root.join("agent.json"), "{}").unwrap();
    let entries = |path: &Path| {
        let out = std::process::Command::new("icacls.exe")
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let before = entries(&root);
    let state = entries(&root.join("state"));
    let sandbox = Sandbox::for_bundle(&root);
    let run = || {
        sandbox.run(
            &SandboxSpec::locked_down("workspace"),
            &CommandSpec::new("cmd", &["/C", "echo ran"], &root),
            &CancelToken::new(),
            None,
        )
    };
    let bundle = Bundle::open(&root, true).unwrap();
    install_windows_shell(&root).unwrap();
    let test = std::panic::catch_unwind(|| {
        assert_ne!(entries(&root), before);
        assert_eq!(entries(&root.join("state")), state);
        assert_eq!(run().unwrap().stdout.trim(), "ran");
        // Retain an original launcher's entry until uninstall, while new commands
        // use only the capability. Neither grant propagates to state.
        bundle.entry_for(bundle.sid(), Some(true)).unwrap();
        let chat = bundle.chat("synthetic retained chat").unwrap();
        assert!(chat.profile().unwrap());
        bundle.entry(Some(false)).unwrap();
        assert!(bundle.profile().unwrap());
        assert!(matches!(run(), Err(SandboxError::Unavailable { .. })));
        bundle.entry(Some(true)).unwrap();
        bundle.set_profile(false).unwrap();
        assert!(bundle.entry(None).unwrap());
        assert!(matches!(run(), Err(SandboxError::Unavailable { .. })));
    });
    uninstall_windows_shell(&root).unwrap();
    uninstall_windows_shell(&root).unwrap();
    assert_eq!(entries(&root), before);
    assert_eq!(entries(&root.join("state")), state);
    assert!(!root.join(".windows-shell-chats").exists());
    if let Err(error) = test {
        std::panic::resume_unwind(error);
    }
}
