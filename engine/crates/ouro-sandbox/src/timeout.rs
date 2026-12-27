//! On macOS, prefer Ouro's `timeout` because the system command can outlive the shell call.

use std::ffi::OsString;
use std::path::PathBuf;

/// The folder that holds it, written if it is missing or an older one; `None` off macOS. It is in
/// this user's own temp folder, which no sandbox profile may write.
pub fn dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use std::{fs, os::unix::fs::PermissionsExt};
        let script = include_str!("timeout.pl");
        let dir = std::env::temp_dir().canonicalize().ok()?.join("ouro-bin");
        let file = dir.join("timeout");
        if fs::read_to_string(&file).ok().as_deref() != Some(script) {
            fs::create_dir_all(&dir).ok()?;
            let new = dir.join(format!(
                "{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            fs::write(&new, script).ok()?;
            fs::set_permissions(&new, fs::Permissions::from_mode(0o755)).ok()?;
            fs::rename(&new, &file).ok()?;
        }
        Some(dir)
    }
    #[cfg(not(target_os = "macos"))]
    None
}

/// Put [`dir`] first on macOS and leave other platforms' paths alone.
pub fn on_path(path: OsString) -> OsString {
    let Some(dir) = dir() else { return path };
    let mut prefixed = dir.into_os_string();
    prefixed.push(":");
    prefixed.push(path);
    prefixed
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn our_timeout_runs_host_commands_even_when_the_host_has_timeout() -> std::io::Result<()> {
    use std::os::unix::fs::symlink;

    let host = tempfile::tempdir()?;
    symlink("/usr/bin/false", host.path().join("timeout"))?;
    symlink("/usr/bin/true", host.path().join("fixture"))?;
    let status = std::process::Command::new("/bin/sh")
        .env_clear()
        .env("PATH", on_path(host.path().into()))
        .args(["-c", "timeout 1 fixture"])
        .status()?;
    assert!(status.success(), "{status}");
    Ok(())
}
