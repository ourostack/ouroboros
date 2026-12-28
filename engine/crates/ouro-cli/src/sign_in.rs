//! On Windows, an entry in the account's `Run` key starts an agent's daemon at each sign-in. `up`
//! writes it, as it writes a Mac's LaunchAgent, and `down` leaves it for the next sign-in.

use crate::minder::is_anothers;
use crate::startup::valid_name;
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

/// Has Windows start the daemon of the agent at `bundle` at sign-in. `Ok(None)` when it did
/// already.
pub(crate) fn keep(
    run: Runner<'_>,
    agent: &str,
    bundle: &Path,
    exe: &Path,
) -> Result<Option<String>, String> {
    let name = name(agent);
    // Without a last `\`, which would keep the quote after it from ending the path.
    let bundle: &Path = &bundle.components().collect::<PathBuf>();
    let wanted = format!("\"{}\" up --bundle \"{}\"", exe.display(), bundle.display());
    let kept = now(run, &name)?;
    if kept.as_ref() == Some(&wanted) {
        return Ok(None);
    }
    if let Some(theirs) = kept.as_deref().and_then(starts)
        && is_anothers(&theirs, bundle)
    {
        return Err(format!(
            "Windows already starts another agent of this name at sign-in, the one at {}; rename or remove one of them",
            theirs.display()
        ));
    }
    if wanted.encode_utf16().count() > LONGEST {
        return Err(format!(
            "Windows runs at most {LONGEST} characters at sign-in, and this is longer: {wanted}; move the agent to a folder with a shorter path"
        ));
    }
    run(
        "reg",
        &["add", KEY, "/v", &name, "/t", "REG_SZ", "/d", &wanted, "/f"],
    )?;
    Ok(Some("Windows starts it each time you sign in".into()))
}

/// Whether Windows starts the daemon of the agent at `bundle` at the next sign-in.
/// Never for a name `up` writes no entry for: a curly quote in one would end PowerShell's string.
pub(crate) fn kept(run: Runner<'_>, agent: &str, bundle: &Path) -> Result<bool, String> {
    if !valid_name(agent) {
        return Ok(false);
    }
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    let theirs = now(run, &name(agent))?.as_deref().and_then(starts);
    Ok(theirs.is_some_and(|theirs| real(&theirs) == real(bundle)))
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
            _ => panic!("{program} {args:?}"),
        }
    }

    #[test]
    fn up_has_it_start_at_sign_in_and_a_copy_elsewhere_does_not_take_that_over() {
        let dir = tempfile::tempdir().unwrap();
        let (mine, theirs) = (dir.path().join("a/me.ouro"), dir.path().join("b/me.ouro"));
        for bundle in [&mine, &theirs] {
            std::fs::create_dir_all(bundle).unwrap();
            std::fs::write(bundle.join("agent.json"), "{}").unwrap();
        }
        let entry = RefCell::new(None);
        let run = reg(&entry);
        let exe = Path::new("ouro-v2.exe");
        assert_eq!(kept(&run, "me", &mine), Ok(false));
        assert!(keep(&run, "me", &mine, exe).unwrap().is_some());
        assert_eq!(keep(&run, "me", &mine, exe), Ok(None));
        let refused = keep(&run, "me", &theirs, exe).unwrap_err();
        assert!(refused.contains("another agent of this name"), "{refused}");
        assert_eq!(kept(&run, "me", &theirs), Ok(false));
        assert_eq!(kept(&run, "me", &mine), Ok(true));
        // The program moved.
        let moved = Path::new("new/ouro-v2.exe");
        assert!(keep(&run, "me", &mine, moved).unwrap().is_some());
        let now = entry.borrow().clone().unwrap();
        assert!(now.starts_with("\"new/ouro-v2.exe\""), "{now}");
    }

    #[test]
    fn a_name_that_up_keeps_no_entry_for_is_never_asked_about() {
        let run = |program: &str, args: &[&str]| -> Result<String, String> {
            panic!("{program} {args:?}")
        };
        let agent = "me\u{2019}, $null); calc; #";
        assert_eq!(kept(&run, agent, Path::new("me.ouro")), Ok(false));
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
        system("reg", &["delete", KEY, "/v", &name(&agent), "/f"]).unwrap();
        assert!(first.unwrap().is_some());
        assert_eq!(again, Ok(None));
        assert!(kept.ends_with("me.ouro\""), "{kept}");
        assert_eq!(starts(&kept).unwrap(), bundle);
        assert_eq!(now(&system, &name(&agent)), Ok(None));
    }
}
