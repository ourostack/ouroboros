//! Linux: Landlock filesystem rulesets plus a seccomp-bpf filter. The ABI-to-rights mapping is
//! pure (and tested everywhere); the syscalls live in the Linux-only `sys` module. Rules are
//! built in the parent, and the child only restricts itself (`pre_exec`) before `exec`, so a
//! failure aborts the spawn and a command never runs unconfined.

use crate::paths::ResolvedPaths;
use std::path::PathBuf;

pub const MAX_KNOWN_ABI: u32 = 5;

pub const EXECUTE: u64 = 1 << 0;
pub const WRITE_FILE: u64 = 1 << 1;
pub const READ_FILE: u64 = 1 << 2;
pub const READ_DIR: u64 = 1 << 3;
pub const REMOVE_DIR: u64 = 1 << 4;
pub const REMOVE_FILE: u64 = 1 << 5;
pub const MAKE_CHAR: u64 = 1 << 6;
pub const MAKE_DIR: u64 = 1 << 7;
pub const MAKE_REG: u64 = 1 << 8;
pub const MAKE_SOCK: u64 = 1 << 9;
pub const MAKE_FIFO: u64 = 1 << 10;
pub const MAKE_BLOCK: u64 = 1 << 11;
pub const MAKE_SYM: u64 = 1 << 12;
pub const REFER: u64 = 1 << 13;
pub const TRUNCATE: u64 = 1 << 14;
pub const IOCTL_DEV: u64 = 1 << 15;

const V1: u64 = (1 << 13) - 1;

/// Every filesystem right the kernel's ABI knows about; asking for a right the kernel does not
/// know is an error, so the handled set is clamped to the probed ABI.
pub fn handled_fs(abi: u32) -> u64 {
    let mut mask = V1;
    if abi >= 2 {
        mask |= REFER;
    }
    if abi >= 3 {
        mask |= TRUNCATE;
    }
    if abi >= 5 {
        mask |= IOCTL_DEV;
    }
    mask
}

pub fn read_rights(abi: u32) -> u64 {
    (EXECUTE | READ_FILE | READ_DIR) & handled_fs(abi)
}

pub fn write_rights(abi: u32) -> u64 {
    let all = WRITE_FILE
        | REMOVE_DIR
        | REMOVE_FILE
        | MAKE_CHAR
        | MAKE_DIR
        | MAKE_REG
        | MAKE_SOCK
        | MAKE_FIFO
        | MAKE_BLOCK
        | MAKE_SYM
        | REFER
        | TRUNCATE
        | IOCTL_DEV;
    (read_rights(abi) | all) & handled_fs(abi)
}

/// Rights that make sense on a single file; the kernel rejects directory-only rights there.
pub fn file_only(rights: u64) -> u64 {
    rights & (EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE | IOCTL_DEV)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RulesetPlan {
    pub handled_fs: u64,
    pub rules: Vec<(PathBuf, u64)>,
}

/// The ruleset for a spec: system directories readable and executable, declared read paths
/// readable and executable, declared list paths listable (their subfolders too, as every rule here
/// covers what is below it), declared write paths fully usable, `/dev/null` writable.
pub fn plan(abi: u32, resolved: &ResolvedPaths, system: &[PathBuf]) -> RulesetPlan {
    let mut rules: Vec<(PathBuf, u64)> = Vec::new();
    let read = read_rights(abi);
    for path in system.iter().chain(resolved.read.iter()) {
        if !resolved.write.contains(path) {
            let device = path.starts_with("/dev");
            rules.push((path.clone(), if device { file_only(read) } else { read }));
        }
    }
    for path in &resolved.list {
        rules.push((path.clone(), READ_DIR));
    }
    for path in &resolved.write {
        rules.push((path.clone(), write_rights(abi)));
    }
    let dev_null = PathBuf::from("/dev/null");
    if dev_null.exists() {
        rules.push((dev_null, file_only(write_rights(abi))));
    }
    RulesetPlan {
        handled_fs: handled_fs(abi),
        rules,
    }
}

#[cfg(target_os = "linux")]
pub use sys::{RealLandlockProbe, abi_version, prepare};

#[cfg(target_os = "linux")]
mod sys {
    use super::*;
    use crate::canary;
    use crate::exec::Launch;
    use crate::probe::{CanaryResult, LandlockProbe};
    use crate::seccomp;
    use crate::spec::{BackendKind, CommandSpec, NetworkScope, SandboxError, SandboxSpec};
    use std::ffi::CString;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    const SYS_CREATE_RULESET: libc::c_long = 444;
    const SYS_ADD_RULE: libc::c_long = 445;
    const SYS_RESTRICT_SELF: libc::c_long = 446;
    const CREATE_RULESET_VERSION: libc::c_ulong = 1;
    const RULE_PATH_BENEATH: libc::c_int = 1;
    const SECCOMP_SET_MODE_FILTER: libc::c_ulong = 1;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
    }

    #[repr(C, packed)]
    struct PathBeneath {
        allowed_access: u64,
        parent_fd: i32,
    }

    fn errno_text() -> String {
        std::io::Error::last_os_error().to_string()
    }

    /// The Landlock ABI version the running kernel reports, capped at the newest known one.
    pub fn abi_version() -> Result<u32, String> {
        // SAFETY: a null attribute pointer with size 0 and the VERSION flag is the documented
        // way to query the ABI; the kernel reads no memory.
        #[allow(unsafe_code)]
        let r = unsafe {
            libc::syscall(
                SYS_CREATE_RULESET,
                std::ptr::null::<RulesetAttr>(),
                0usize,
                CREATE_RULESET_VERSION,
            )
        };
        if r < 1 {
            return Err(errno_text());
        }
        Ok((r as u32).min(MAX_KNOWN_ABI))
    }

    pub fn seccomp_available() -> bool {
        arch_values().is_some() && {
            // SAFETY: PR_GET_SECCOMP takes no pointers and only reads this process's mode.
            #[allow(unsafe_code)]
            let mode = unsafe { libc::prctl(libc::PR_GET_SECCOMP) };
            mode >= 0
        }
    }

    /// `(AUDIT_ARCH value, reject x32)` for architectures with vetted syscall tables.
    fn arch_values() -> Option<(u32, bool)> {
        if cfg!(target_arch = "x86_64") {
            Some((0xC000_003E, true))
        } else if cfg!(target_arch = "aarch64") {
            Some((0xC000_00B7, false))
        } else {
            None
        }
    }

    fn denied_syscalls() -> Vec<u32> {
        [
            libc::SYS_ptrace,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_pivot_root,
            libc::SYS_reboot,
            libc::SYS_kexec_load,
            libc::SYS_init_module,
            libc::SYS_finit_module,
            libc::SYS_delete_module,
            libc::SYS_swapon,
            libc::SYS_swapoff,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            libc::SYS_setns,
            libc::SYS_unshare,
        ]
        .iter()
        .map(|n| *n as u32)
        .collect()
    }

    fn open_path(path: &std::path::Path) -> Result<OwnedFd, SandboxError> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| SandboxError::InvalidSpec("allowlist path contains NUL".into()))?;
        // SAFETY: `c` is a valid NUL-terminated string for the duration of the call.
        #[allow(unsafe_code)]
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(SandboxError::Spawn(format!(
                "cannot open {} for the Landlock ruleset: {}",
                path.display(),
                errno_text()
            )));
        }
        // SAFETY: `fd` was just returned by open(2) and is owned by nobody else.
        #[allow(unsafe_code)]
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn build_ruleset(plan: &RulesetPlan, granted: &ResolvedPaths) -> Result<OwnedFd, SandboxError> {
        let attr = RulesetAttr {
            handled_access_fs: plan.handled_fs,
        };
        // SAFETY: `attr` is a live repr(C) struct whose size is passed alongside the pointer.
        #[allow(unsafe_code)]
        let fd = unsafe {
            libc::syscall(
                SYS_CREATE_RULESET,
                &attr as *const RulesetAttr,
                std::mem::size_of::<RulesetAttr>(),
                0 as libc::c_ulong,
            )
        };
        if fd < 0 {
            return Err(SandboxError::Spawn(format!(
                "landlock_create_ruleset failed: {}",
                errno_text()
            )));
        }
        // SAFETY: the syscall returned a fresh file descriptor that we now own.
        #[allow(unsafe_code)]
        let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        for (path, rights) in &plan.rules {
            let parent = open_path(path)?;
            if granted.read.contains(path) || granted.list.contains(path) {
                // The folder opened must be the one that was checked.
                let opened = std::fs::read_link(format!(
                    "/proc/self/fd/{}",
                    std::os::fd::AsRawFd::as_raw_fd(&parent)
                ))
                .map_err(|e| {
                    SandboxError::Spawn(format!("cannot read /proc to check a folder: {e}"))
                })?;
                if opened != *path {
                    return Err(SandboxError::InvalidSpec(format!(
                        "allowlist path {} changed while the command was starting, so nothing ran. Fix: run it again",
                        path.display()
                    )));
                }
            }
            let beneath = PathBeneath {
                allowed_access: if path.is_dir() {
                    *rights
                } else {
                    file_only(*rights)
                },
                parent_fd: std::os::fd::AsRawFd::as_raw_fd(&parent),
            };
            // SAFETY: `beneath` is a live packed struct matching the kernel's
            // landlock_path_beneath_attr and the ruleset fd is valid.
            #[allow(unsafe_code)]
            let r = unsafe {
                libc::syscall(
                    SYS_ADD_RULE,
                    std::os::fd::AsRawFd::as_raw_fd(&ruleset),
                    RULE_PATH_BENEATH,
                    &beneath as *const PathBeneath,
                    0 as libc::c_uint,
                )
            };
            if r != 0 {
                return Err(SandboxError::Spawn(format!(
                    "landlock_add_rule for {} failed: {}",
                    path.display(),
                    errno_text()
                )));
            }
        }
        Ok(ruleset)
    }

    pub fn prepare(spec: &SandboxSpec, cmd: &CommandSpec) -> Result<Launch, SandboxError> {
        let abi = abi_version().map_err(|why| SandboxError::Unavailable {
            missing: vec![format!(
                "landlock: the kernel reports no usable ABI ({why})"
            )],
        })?;
        let resolved = crate::paths::resolve(spec)?;
        let mut plan = plan(abi, &resolved, &crate::paths::system_read_paths());
        if spec.guest {
            plan.rules
                .iter_mut()
                .for_each(|rule| rule.1 &= !(MAKE_SYM | MAKE_FIFO));
        }
        let ruleset = build_ruleset(&plan, &resolved)?;

        let deny_net = spec.network == NetworkScope::Deny;
        let filter = match arch_values() {
            Some((audit_arch, reject_x32)) => Some(seccomp::build(&seccomp::FilterSpec {
                audit_arch,
                reject_x32,
                denied: &denied_syscalls(),
                deny_inet_socket: deny_net.then_some(libc::SYS_socket as u32),
            })),
            None if deny_net => {
                return Err(SandboxError::Unavailable {
                    missing: vec![
                        "landlock: no seccomp filter for this CPU architecture, so network denial cannot be enforced".into(),
                    ],
                });
            }
            None => None,
        };
        let memory = spec.limits.memory_bytes;

        let mut command = Command::new(&cmd.program);
        command
            .args(&cmd.args)
            .current_dir(&cmd.cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .envs(cmd.env.iter().map(|(k, v)| (k, v)));
        let raw = std::os::fd::AsRawFd::as_raw_fd(&ruleset);
        // SAFETY: the closure runs between fork and exec and only makes direct syscalls with
        // data built before the fork (no allocation, no locks). `ruleset` is moved into the
        // closure so the descriptor stays open until the Command is dropped.
        #[allow(unsafe_code)]
        unsafe {
            command.pre_exec(move || {
                let _keep = &ruleset;
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::syscall(SYS_RESTRICT_SELF, raw, 0 as libc::c_uint) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(bytes) = memory {
                    let lim = libc::rlimit {
                        rlim_cur: bytes as libc::rlim_t,
                        rlim_max: bytes as libc::rlim_t,
                    };
                    if libc::setrlimit(libc::RLIMIT_AS, &lim) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                if let Some(prog) = &filter {
                    let fprog = libc::sock_fprog {
                        len: prog.len() as u16,
                        filter: prog.as_ptr() as *mut libc::sock_filter,
                    };
                    if libc::syscall(
                        libc::SYS_seccomp,
                        SECCOMP_SET_MODE_FILTER,
                        0 as libc::c_ulong,
                        &fprog as *const libc::sock_fprog,
                    ) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        Ok(Launch {
            command,
            backend: BackendKind::Landlock,
            container: None,
        })
    }

    pub struct RealLandlockProbe;

    impl LandlockProbe for RealLandlockProbe {
        fn abi_version(&self) -> Result<u32, String> {
            abi_version()
        }

        fn seccomp_available(&self) -> bool {
            seccomp_available()
        }

        fn memory_rlimit_available(&self) -> bool {
            true
        }

        fn canary(&self) -> CanaryResult {
            canary::run_canary(&|s, c| prepare(s, c), false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handled_rights_track_the_abi() {
        assert_eq!(handled_fs(1), V1);
        assert_eq!(handled_fs(1) & REFER, 0);
        assert_ne!(handled_fs(2) & REFER, 0);
        assert_eq!(handled_fs(2) & TRUNCATE, 0);
        assert_ne!(handled_fs(3) & TRUNCATE, 0);
        assert_eq!(handled_fs(4), handled_fs(3));
        assert_ne!(handled_fs(5) & IOCTL_DEV, 0);
    }

    #[test]
    fn write_rights_never_exceed_what_the_kernel_handles() {
        for abi in 1..=MAX_KNOWN_ABI {
            assert_eq!(write_rights(abi) & !handled_fs(abi), 0);
            assert_eq!(read_rights(abi) & WRITE_FILE, 0);
            assert_ne!(write_rights(abi) & WRITE_FILE, 0);
        }
    }

    #[test]
    fn files_get_only_file_rights() {
        let rights = file_only(write_rights(5));
        assert_eq!(rights & (MAKE_DIR | REMOVE_DIR | READ_DIR | REFER), 0);
        assert_ne!(rights & WRITE_FILE, 0);
    }

    #[test]
    fn plan_separates_read_and_write_roots() {
        let resolved = ResolvedPaths {
            read: vec![PathBuf::from("/work"), PathBuf::from("/scratch")],
            write: vec![PathBuf::from("/scratch")],
            list: vec![PathBuf::from("/part")],
        };
        let p = plan(3, &resolved, &[PathBuf::from("/usr")]);
        let find = |name: &str| {
            p.rules
                .iter()
                .find(|(path, _)| path == &PathBuf::from(name))
                .map(|(_, r)| *r)
        };
        assert_eq!(find("/usr"), Some(read_rights(3)));
        assert_eq!(find("/work"), Some(read_rights(3)));
        assert_eq!(find("/scratch"), Some(write_rights(3)));
        assert_eq!(find("/part"), Some(READ_DIR));
        assert_eq!(
            p.rules
                .iter()
                .filter(|(path, _)| path == &PathBuf::from("/scratch"))
                .count(),
            1
        );
    }
}
