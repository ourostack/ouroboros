//! macOS Seatbelt: an SBPL profile that denies everything and then allows exactly the declared
//! filesystem scope and network scope, applied through `sandbox-exec`.

use crate::exec::Launch;
use crate::paths::{self, ResolvedPaths};
use crate::spec::{BackendKind, CommandSpec, NetworkScope, SYSTEM_PATH, SandboxError, SandboxSpec};
use std::path::Path;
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
         (allow signal (target self) (target same-sandbox))\n\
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
        NetworkScope::Unrestricted => p.push_str("(allow network*)\n"),
    }
    p
}

pub fn prepare(spec: &SandboxSpec, cmd: &CommandSpec) -> Result<Launch, SandboxError> {
    let resolved = paths::resolve(spec)?;
    let mut profile = profile(&resolved, &paths::system_read_paths(), spec.network);
    if spec.plain_files {
        profile.push_str("(deny file-write-create (vnode-type SYMLINK) (vnode-type FIFO))\n");
    }
    let mut command = Command::new(SANDBOX_EXEC);
    command
        .arg("-p")
        .arg(profile)
        .arg("--")
        .arg(&cmd.program)
        .args(&cmd.args)
        .current_dir(&cmd.cwd)
        .env_clear()
        .env("PATH", crate::timeout::on_path(SYSTEM_PATH.into()))
        .envs(cmd.env.iter().map(|(k, v)| (k, v)));
    Ok(Launch {
        command,
        backend: BackendKind::Seatbelt,
        container: None,
    })
}
