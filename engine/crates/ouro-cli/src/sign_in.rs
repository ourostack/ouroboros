//! On Windows, an entry in the account's `Run` key starts an agent's daemon at each sign-in. `up`
//! writes it and `down` takes it away.

use crate::minder::not_anothers;
use ouro_daemon::heart::launchd::Runner;
use std::path::{Path, PathBuf};

const KEY: &str = r"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run";
// 260 characters: Microsoft, "Run and RunOnce Registry Keys", the longest command line Windows
// runs from there; certain.
const LONGEST: usize = 260;

fn name(agent: &str) -> String {
    format!("Ouro {agent}")
}

/// The command the entry `name` runs now. `reg query` answers in the console's code page, which
/// mangles a path such as `C:\Users\José`. A new account may have no such key yet, which this reads
/// as no entry.
fn now(run: Runner<'_>, name: &str) -> Result<Option<String>, String> {
    let quoted = |text: &str| format!("'{}'", text.replace('\'', "''"));
    let ask = format!(
        "[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); [Microsoft.Win32.Registry]::GetValue({}, {}, $null)",
        quoted(KEY),
        quoted(name)
    );
    let said = run(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", &ask],
    )?;
    Ok(Some(said.trim().to_owned()).filter(|command| !command.is_empty()))
}

/// The agent folder a command written here starts.
fn starts(command: &str) -> Option<PathBuf> {
    let (_, rest) = command.split_once(" up --bundle \"")?;
    rest.strip_suffix('"').map(PathBuf::from)
}

/// What `up` does about it: only a plain `up` can be started again with nothing lost, and what
/// started one that already ran isn't known.
pub(crate) fn for_up(
    run: Runner<'_>,
    agent: &str,
    bundle: &Path,
    exe: &Path,
    plain: Option<bool>,
) -> Result<Option<String>, String> {
    if plain == Some(true) {
        return keep(run, agent, bundle, exe);
    }
    let name = name(agent);
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    match now(run, &name)?.as_deref().and_then(starts) {
        Some(kept) if real(&kept) == real(bundle) => Ok(None),
        _ => Err("Windows starts only a plain `ouro-v2 up` again, one without other flags; run `ouro-v2 down`, then that, to have it do so".into()),
    }
}

/// Has Windows start the daemon of the agent at `bundle` at sign-in. `Ok(None)` when it did
/// already.
fn keep(run: Runner<'_>, agent: &str, bundle: &Path, exe: &Path) -> Result<Option<String>, String> {
    let name = name(agent);
    // Without a last `\`, which would keep the quote after it from ending the path.
    let bundle: &Path = &bundle.components().collect::<PathBuf>();
    let wanted = format!("\"{}\" up --bundle \"{}\"", exe.display(), bundle.display());
    let kept = now(run, &name)?;
    if kept.as_ref() == Some(&wanted) {
        return Ok(None);
    }
    not_anothers(&name, kept.as_deref().and_then(starts), bundle)?;
    if wanted.encode_utf16().count() > LONGEST {
        return Err(format!(
            "Windows runs at most {LONGEST} characters at sign-in, and this is longer: {wanted}"
        ));
    }
    run(
        "reg",
        &["add", KEY, "/v", &name, "/t", "REG_SZ", "/d", &wanted, "/f"],
    )?;
    Ok(Some("it starts again each time you sign in".into()))
}

/// Keeps Windows from starting it at sign-in.
pub(crate) fn stop(run: Runner<'_>, agent: &str, bundle: &Path) -> Result<(), String> {
    let name = name(agent);
    let Some(kept) = now(run, &name)? else {
        return Ok(());
    };
    if not_anothers(&name, starts(&kept), bundle).is_err() {
        return Ok(());
    }
    run("reg", &["delete", KEY, "/v", &name, "/f"]).map(|_| ())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// `reg` with one entry in it.
    fn reg(
        entry: &RefCell<Option<String>>,
    ) -> impl Fn(&str, &[&str]) -> Result<String, String> + '_ {
        move |program, args| match args {
            _ if program == "powershell" => Ok(entry.borrow().clone().unwrap_or_default() + "\r\n"),
            ["add", _, _, _, _, _, _, command, _] => {
                *entry.borrow_mut() = Some((*command).to_owned());
                Ok(String::new())
            }
            _ => {
                *entry.borrow_mut() = None;
                Ok(String::new())
            }
        }
    }

    #[test]
    fn up_has_it_start_at_sign_in_and_down_stops_that() {
        let dir = tempfile::tempdir().unwrap();
        let (mine, theirs) = (dir.path().join("a/me.ouro"), dir.path().join("b/me.ouro"));
        for bundle in [&mine, &theirs] {
            std::fs::create_dir_all(bundle).unwrap();
            std::fs::write(bundle.join("agent.json"), "{}").unwrap();
        }
        let entry = RefCell::new(None);
        let run = reg(&entry);
        let exe = Path::new("ouro-v2.exe");
        assert!(keep(&run, "me", &mine, exe).unwrap().is_some());
        assert_eq!(keep(&run, "me", &mine, exe), Ok(None));
        // A copy of the agent elsewhere neither takes the entry over nor removes it.
        let refused = keep(&run, "me", &theirs, exe).unwrap_err();
        assert!(refused.contains("another agent of this name"), "{refused}");
        stop(&run, "me", &theirs).unwrap();
        assert!(entry.borrow().is_some());
        stop(&run, "me", &mine).unwrap();
        assert!(entry.borrow().is_none());
        stop(&run, "me", &mine).unwrap();
    }

    #[test]
    fn only_a_plain_up_is_started_at_sign_in() {
        let entry = RefCell::new(None);
        let run = reg(&entry);
        let up = |plain| for_up(&run, "me", Path::new("me.ouro"), Path::new("v2.exe"), plain);
        assert!(up(None).unwrap_err().contains("plain"));
        assert!(up(Some(false)).unwrap_err().contains("plain"));
        assert!(entry.borrow().is_none());
        assert!(up(Some(true)).unwrap().is_some());
        assert_eq!(up(Some(false)), Ok(None));
        assert_eq!(up(None), Ok(None));
    }

    #[test]
    fn a_command_too_long_for_sign_in_is_said() {
        let entry = RefCell::new(None);
        let deep = PathBuf::from("d".repeat(LONGEST));
        let refused = keep(&reg(&entry), "me", &deep, Path::new("ouro-v2.exe")).unwrap_err();
        assert!(refused.contains("at most 260 characters"), "{refused}");
        assert!(entry.borrow().is_none());
    }

    /// Windows' own `reg` keeps the quotes and gives the same command back.
    #[cfg(windows)]
    #[test]
    fn windows_keeps_the_entry_as_written() {
        use ouro_daemon::heart::launchd::system;
        let bundle = Path::new("C:\\Users\\Zo\u{eb}\\a folder\\me.ouro\\");
        let agent = format!("test {}", std::process::id());
        let exe = Path::new(r"C:\Program Files\ouro-v2.exe");
        let first = keep(&system, &agent, bundle, exe);
        let again = keep(&system, &agent, bundle, exe);
        let kept = now(&system, &name(&agent)).unwrap().unwrap();
        stop(&system, &agent, bundle).unwrap();
        assert!(first.unwrap().is_some());
        assert_eq!(again, Ok(None));
        assert!(kept.ends_with("me.ouro\""), "{kept}");
        assert_eq!(starts(&kept).unwrap(), bundle);
        assert_eq!(now(&system, &name(&agent)), Ok(None));
    }
}
