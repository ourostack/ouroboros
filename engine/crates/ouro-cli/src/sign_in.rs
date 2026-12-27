//! On Windows, an entry in the account's `Run` key starts an agent's daemon at each sign-in. `up`
//! writes it and `down` takes it away.

use crate::minder::not_anothers;
use ouro_daemon::heart::launchd::Runner;
use std::path::{Path, PathBuf};

const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
// 260 characters: Microsoft, "Run and RunOnce Registry Keys", the longest command line Windows
// runs from there; certain.
const LONGEST: usize = 260;

fn name(agent: &str) -> String {
    format!("Ouro {agent}")
}

/// The command the entry `name` runs now.
fn now(run: Runner<'_>, name: &str) -> Option<String> {
    let said = run("reg", &["query", KEY, "/v", name]).ok()?;
    let (_, command) = said.split_once("REG_SZ")?;
    Some(command.trim().to_owned())
}

/// The agent folder a command written here starts.
fn starts(command: &str) -> Option<PathBuf> {
    let (_, rest) = command.split_once(" up --bundle \"")?;
    rest.strip_suffix('"').map(PathBuf::from)
}

/// Has Windows start the daemon of the agent at `bundle` at sign-in. `Ok(None)` when it did
/// already.
pub(crate) fn keep(
    run: Runner<'_>,
    agent: &str,
    bundle: &Path,
    exe: &Path,
) -> Result<Option<String>, String> {
    let name = name(agent);
    let wanted = format!("\"{}\" up --bundle \"{}\"", exe.display(), bundle.display());
    let kept = now(run, &name);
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
    let Some(kept) = now(run, &name) else {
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
        move |_, args| match args {
            ["query", _, _, name] => entry
                .borrow()
                .as_ref()
                .map(|e| format!("\r\n{KEY}\r\n    {name}    REG_SZ    {e}\r\n\r\n"))
                .ok_or_else(|| "not there".into()),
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
        let bundle = Path::new(r"C:\Users\Nora\a folder\me.ouro");
        let agent = format!("test {}", std::process::id());
        let exe = Path::new(r"C:\Program Files\ouro-v2.exe");
        let first = keep(&system, &agent, bundle, exe);
        let again = keep(&system, &agent, bundle, exe);
        stop(&system, &agent, bundle).unwrap();
        assert!(first.unwrap().is_some());
        assert_eq!(again, Ok(None));
        assert_eq!(now(&system, &name(&agent)), None);
    }
}
