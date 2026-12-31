//! On macOS, prefer Ouro's `timeout` because the system command can outlive the shell call, and
//! its `pkill` and `pgrep` because the system ones take options after the pattern for patterns.

use std::ffi::OsString;
use std::path::PathBuf;

/// The folder that holds them, each written if it is missing or an older one; `None` off macOS. It
/// is in this user's own temp folder, which no sandbox profile may write.
pub fn dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = std::env::temp_dir().canonicalize().ok()?.join("ouro-bin");
        for (name, script) in [
            ("timeout", include_str!("timeout.pl")),
            ("pkill", include_str!("pkill.pl")),
            ("pgrep", include_str!("pkill.pl")),
        ] {
            let file = dir.join(name);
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

#[cfg(all(test, target_os = "macos"))]
#[test]
fn options_after_a_pattern_still_narrow_it() -> std::io::Result<()> {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Command;

    // Each in a group of its own. Only the first group is named, after the pattern.
    let sleeper = || {
        Command::new("/bin/sleep")
            .arg("86399")
            .process_group(0)
            .spawn()
    };
    let (mut named, mut other) = (sleeper()?, sleeper()?);
    let shell = |script: String| {
        Command::new("/bin/sh")
            .env("PATH", on_path("/usr/bin:/bin".into()))
            .args(["-c", &script])
            .output()
    };
    let group = named.id();
    let found = shell(format!("pgrep -f 'sleep 86399' -g {group}"))?;
    // Signal 0 ends nothing, so a pkill that finds too much is caught before it can.
    let tried = shell(format!("pkill -0 -l -f 'sleep 86399' -g {group}"))?;
    let text = |out: &std::process::Output| String::from_utf8_lossy(&out.stdout).into_owned();
    let narrowed =
        text(&found) == format!("{group}\n") && text(&tried) == format!("kill -0 {group}\n");
    let killed = narrowed
        .then(|| shell(format!("pkill -f 'sleep 86399' -g {group} -KILL")))
        .transpose()?;
    let still_running = other.try_wait()?.is_none();
    other.kill()?;
    other.wait()?;
    if !killed.is_some_and(|out| out.status.success()) {
        named.kill()?;
    }
    let ended_by = named.wait()?.signal();
    assert!(narrowed, "{found:?} {tried:?}");
    assert_eq!(ended_by, Some(9));
    assert!(still_running, "it ended a process outside the group");
    Ok(())
}
