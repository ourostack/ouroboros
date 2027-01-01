//! macOS Seatbelt: an SBPL profile that denies everything and then allows exactly the declared
//! filesystem scope and network scope, applied through `sandbox-exec`.

use crate::exec::Launch;
use crate::paths::{self, ResolvedPaths};
use crate::spec::{BackendKind, CommandSpec, NetworkScope, SYSTEM_PATH, SandboxError, SandboxSpec};
use std::path::Path;
use std::process::Command;

pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

fn quoted(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn filters(paths: &[std::path::PathBuf]) -> String {
    paths
        .iter()
        .map(|p| format!("(subpath {})", quoted(p)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Apple's bash (`/bin/sh` too) ignores `TMPDIR` for heredocs and here-strings: it takes the first
/// of `/var/tmp` and `/tmp` that looks writable, else the current folder. The first rule makes
/// `/var/tmp` look writable but lets nothing be created there; the second opens only bash's files.
const BASH_HEREDOCS: &str = "(allow file-write-data (literal \"/private/var/tmp\"))\n\
     (allow file-read-data file-write-create file-write-data file-write-unlink \
      (require-all (vnode-type REGULAR-FILE) (regex #\"^/private/var/tmp/sh-thd-[0-9]+$\")))\n";

/// What macOS needs to read and write a HEIC, the iPhone's photo format: its video coders, which
/// run outside the command, and the memory it shares pictures with them in. Without the decoder
/// `sips` writes a broken JPEG and exits 0; without the encoder it hangs on writing a HEIC.
const PICTURES: &str = "(allow mach-lookup (global-name \"com.apple.coremedia.videodecoder\") \
     (global-name \"com.apple.coremedia.videoencoder\"))\n\
     (allow iokit-open (iokit-user-client-class \"IOSurfaceRootUserClient\"))\n";

/// All that a guest's command may start on macOS: the system's everyday programs, which run no
/// code but the shell's own.
pub const GUEST_PROGRAMS: &[&str] = &[
    "[", "awk", "base64", "basename", "bash", "bc", "bsdtar", "cat", "chmod", "cksum", "cmp",
    "comm", "cp", "cut", "dash", "date", "dd", "diff", "dirname", "du", "echo", "egrep", "env",
    "expr", "false", "fgrep", "file", "find", "fold", "grep", "gunzip", "gzip", "head", "hexdump",
    "iconv", "id", "join", "jq", "kill", "ln", "ls", "md5", "mkdir", "mktemp", "mv", "nl", "od",
    "paste", "printf", "pwd", "readlink", "realpath", "rev", "rm", "rmdir", "sed", "seq", "sh",
    "sleep", "sort", "split", "stat", "tail", "tar", "tee", "test", "timeout", "touch", "tr",
    "true", "uname", "uniq", "unzip", "wc", "which", "xargs", "xxd", "zip", "zsh",
];

/// What a guest's profile ends with ([`SandboxSpec::guest`]). It loads the system's own libraries.
fn guest_rules() -> String {
    let programs = GUEST_PROGRAMS.iter().flat_map(|name| {
        ["/bin", "/usr/bin", "/sbin"].map(|dir| format!("(literal \"{dir}/{name}\")"))
    });
    format!(
        "(deny file-write-create (vnode-type SYMLINK) (vnode-type FIFO))\n\
         (deny process-exec)\n(allow process-exec {})\n\
         (deny file-map-executable)\n\
         (allow file-map-executable (subpath \"/usr/lib\") (subpath \"/System\") \
          (subpath \"/usr/bin\") (subpath \"/bin\") (subpath \"/sbin\"))\n",
        programs.collect::<Vec<_>>().join(" ")
    )
}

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
    for dir in &resolved.list {
        p.push_str(&format!("(allow file-read* (literal {}))\n", quoted(dir)));
    }
    if !resolved.write.is_empty() {
        p.push_str(&format!(
            "(allow file-write* {})\n",
            filters(&resolved.write)
        ));
        // A command changes what is in a folder, never which folder it is.
        for path in &resolved.write {
            p.push_str(&format!(
                "(deny file-write-unlink (require-all (vnode-type DIRECTORY) (literal {})))\n",
                quoted(path)
            ));
        }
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
    let path = if spec.guest {
        profile.push_str(&guest_rules());
        // Guests can run the system's timeout, but not the Perl wrapper.
        SYSTEM_PATH.into()
    } else {
        profile.push_str(PICTURES);
        crate::timeout::on_path(SYSTEM_PATH.into())
    };
    let mut command = Command::new(SANDBOX_EXEC);
    command
        .arg("-p")
        .arg(profile)
        .arg("--")
        .arg(&cmd.program)
        .args(&cmd.args)
        .current_dir(&cmd.cwd)
        .env_clear()
        .env("PATH", path)
        .envs(cmd.env.iter().map(|(k, v)| (k, v)));
    Ok(Launch {
        command,
        #[cfg(windows)]
        windows_shell_source: None,
        backend: BackendKind::Seatbelt,
        container: None,
    })
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn a_guest_can_run_the_timeout_its_shell_finds() -> Result<(), Box<dyn std::error::Error>> {
    let mut spec = SandboxSpec::locked_down("guest");
    spec.guest = true;
    let script = "if command -v timeout; then timeout 1 true; else test ! -x /usr/bin/timeout; fi";
    let cmd = CommandSpec::new("/bin/sh", &["-c", script], "/");
    let out = prepare(&spec, &cmd)?.command.output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(())
}
