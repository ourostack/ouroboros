//! The `timeout` command macOS lacks. Every child finds it on `PATH` after the host's own folders,
//! so a real one wins. Linux ships one, and Windows' own `timeout` only waits.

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

/// `path` with [`dir`] last.
pub fn on_path(mut path: OsString) -> OsString {
    if let Some(dir) = dir() {
        path.push(":");
        path.push(dir);
    }
    path
}
