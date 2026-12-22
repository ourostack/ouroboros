//! macOS Seatbelt: an SBPL profile that denies everything and then allows exactly the declared
//! filesystem scope and network scope, applied through `sandbox-exec`. A spec carrying the
//! owner's execution capability ([`OwnerExecution`]) also gets the few rules that let the owner's
//! own commands see processes, run the tools on their `PATH`, or use their login
//! Keychain.

use crate::exec::Launch;
use crate::paths::{self, ResolvedPaths};
use crate::spec::{
    BackendKind, CommandSpec, NetworkScope, SandboxError, SandboxSpec, child_path, owner_tool_dirs,
};
use ouro_core::policy::OwnerExecution;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

fn quote(path: &Path) -> String {
    let text = path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("(subpath \"{text}\")")
}

fn filters(paths: &[std::path::PathBuf]) -> String {
    paths.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ")
}

/// Apple's bash (`/bin/sh` too) ignores `TMPDIR` for heredocs and here-strings: it takes the first
/// of `/var/tmp` and `/tmp` that looks writable, else the current folder. The first rule makes
/// `/var/tmp` look writable but lets nothing be created there; the second opens only bash's files.
const BASH_HEREDOCS: &str = "(allow file-write-data (literal \"/private/var/tmp\"))\n\
     (allow file-read-data file-write-create file-write-data file-write-unlink \
      (require-all (vnode-type REGULAR-FILE) (regex #\"^/private/var/tmp/sh-thd-[0-9]+$\")))\n";

/// The SBPL text for a profile whose paths are already canonical.
pub fn profile(
    resolved: &ResolvedPaths,
    system: &[std::path::PathBuf],
    network: NetworkScope,
) -> String {
    let mut p = String::from(
        "(version 1)\n(deny default)\n\
         (allow process-exec)\n(allow process-fork)\n\
         (allow signal (target self))\n\
         (allow process-info* (target self))\n\
         (allow sysctl-read)\n\
         (allow file-read-metadata)\n\
         (allow file-read* (literal \"/\"))\n\
         (allow user-preference-read)\n\
         (allow mach-lookup\n\
           (global-name \"com.apple.system.opendirectoryd.libinfo\")\n\
           (global-name \"com.apple.system.notification_center\")\n\
           (global-name \"com.apple.logd\")\n\
           (global-name \"com.apple.diagnosticd\")\n\
           (global-name \"com.apple.trustd.agent\"))\n\
         (allow file-write-data (literal \"/dev/null\") (literal \"/dev/dtracehelper\") \
          (subpath \"/dev/fd\"))\n\
         (deny file-ioctl (literal \"/dev/tty\"))\n",
    );
    p.push_str(BASH_HEREDOCS);
    let mut read = system.to_vec();
    read.extend(resolved.read.iter().cloned());
    p.push_str(&format!("(allow file-read* {})\n", filters(&read)));
    if !resolved.write.is_empty() {
        p.push_str(&format!(
            "(allow file-write* {})\n",
            filters(&resolved.write)
        ));
    }
    match network {
        NetworkScope::Deny => {}
        NetworkScope::Loopback => p.push_str(
            "(allow network-outbound (remote ip \"localhost:*\"))\n\
             (allow network-bind (local ip \"localhost:*\"))\n\
             (allow network-inbound (local ip \"localhost:*\"))\n",
        ),
        // `imsg` there reads its person's Messages for `read_chat`; a shell that reached its socket
        // could also ask it to send or delete.
        NetworkScope::Unrestricted => p.push_str(
            "(allow network*)\n\
             (deny network-outbound (regex #\"/\\.ouro-cli/imsg/\"))\n",
        ),
    }
    p
}

/// The rules [`OwnerExecution`] adds to a profile; empty for the strict sandbox.
pub fn owner_rules(owner: OwnerExecution) -> String {
    let mut rules = String::new();
    if owner.process_list {
        // `pgrep` asks sysmond for the process table. `ps` and `top` are setuid, and Seatbelt
        // refuses to start a setuid program inside a sandbox ("Operation not permitted"), so these
        // two system binaries, on the sealed system volume, run outside it. They read process
        // information and start nothing. Signals still reach only the command's own processes.
        rules.push_str(
            "(allow mach-lookup (global-name \"com.apple.sysmond\"))\n\
             (allow process-exec (literal \"/bin/ps\") (literal \"/usr/bin/top\") (with no-sandbox))\n",
        );
    }
    if owner.keychain {
        // securityd hands the login Keychain's items to `security`, `gh` and `hey`; dirhelper
        // resolves the per-user temp and cache folders (`confstr(DARWIN_USER_TEMP_DIR)`), which
        // `xcrun` behind `/usr/bin/git` asks for. Both are lookups only: no file or network rule.
        rules.push_str(
            "(allow mach-lookup (global-name \"com.apple.SecurityServer\") (global-name \"com.apple.bsd.dirhelper\"))\n",
        );
    }
    rules
}

/// Where the tools on the owner's `PATH` are installed, so they can run: each tool directory's
/// prefix (Homebrew's `/opt/homebrew`, `~/.local` where uv and pipx link their tools,
/// `/usr/local`) and `/Applications`, where apps keep the command-line tools Homebrew links to.
/// Read-only, like the system paths.
pub fn owner_install_roots(tool_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = tool_dirs
        .iter()
        .filter_map(|d| d.parent().map(Path::to_path_buf))
        .collect();
    roots.push(PathBuf::from("/Applications"));
    roots.retain(|r| r.is_dir());
    roots
}

/// What a Seatbelt launch is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatbeltPlan {
    /// The SBPL text.
    pub profile: String,
    /// The child's `PATH`.
    pub path: String,
    /// Variables the child gets beyond `PATH`, before the command's own: `HOME` when the owner's
    /// login session is granted, since the tools that sign in there look for it.
    pub env: Vec<(String, String)>,
}

/// The profile and `PATH` for `spec`, with `home` locating the owner's `~/.local/bin`.
pub fn plan(spec: &SandboxSpec, home: Option<&Path>) -> Result<SeatbeltPlan, SandboxError> {
    let mut resolved = paths::resolve(spec)?;
    let mut tool_dirs = Vec::new();
    if spec.owner.inherit_path {
        tool_dirs = owner_tool_dirs(home);
        // These roots are optional: one that vanished since it was listed is skipped, not fatal.
        for root in owner_install_roots(&tool_dirs) {
            if let Ok(root) = paths::canonical(&root)
                && !resolved.read.contains(&root)
            {
                resolved.read.push(root);
            }
        }
    }
    let mut text = profile(&resolved, &paths::system_read_paths(), spec.network);
    text.push_str(&owner_rules(spec.owner));
    let env = match home {
        Some(home) if spec.owner.keychain => {
            vec![("HOME".to_string(), home.to_string_lossy().into_owned())]
        }
        _ => Vec::new(),
    };
    Ok(SeatbeltPlan {
        profile: text,
        path: child_path(&tool_dirs),
        env,
    })
}

pub fn prepare(spec: &SandboxSpec, cmd: &CommandSpec) -> Result<Launch, SandboxError> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let plan = plan(spec, home.as_deref())?;
    let mut command = Command::new(SANDBOX_EXEC);
    command
        .arg("-p")
        .arg(plan.profile)
        .arg("--")
        .arg(&cmd.program)
        .args(&cmd.args)
        .current_dir(&cmd.cwd)
        .env_clear()
        .env("PATH", plan.path)
        .envs(plan.env)
        .envs(cmd.env.iter().map(|(k, v)| (k, v)));
    Ok(Launch {
        command,
        backend: BackendKind::Seatbelt,
        container: None,
    })
}
