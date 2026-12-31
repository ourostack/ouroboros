//! The daemon's own job for a plain `up`. Never start a service beside a live daemon.

use ouro_daemon::heart::launchd::{self, Runner, Service};
use serde_json::json;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

pub(crate) fn valid_name(agent: &str) -> bool {
    !agent.is_empty()
        && agent
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b))
}

pub(crate) fn unit_agent(agent: &str) -> String {
    agent.replace(' ', "\\x20")
}

/// An interruption must leave either the old job or the whole new one. Only the minder
/// replaces an existing job, after checking which bundle it belongs to.
pub(crate) fn write_job(
    path: &Path,
    text: &str,
    plist: Option<Runner<'_>>,
    replace: bool,
) -> Result<(), String> {
    let io = |e: std::io::Error| format!("can't write {}: {e}", path.display());
    let dir = path.parent().ok_or("no service directory")?;
    fs::create_dir_all(dir).map_err(io)?;
    let mut file = NamedTempFile::new_in(dir).map_err(io)?;
    file.write_all(text.as_bytes()).map_err(io)?;
    if let Some(run) = plist {
        let source = file;
        file = NamedTempFile::new_in(dir).map_err(io)?;
        run(
            "plutil",
            &[
                "-convert",
                "xml1",
                "-o",
                &file.path().to_string_lossy(),
                &source.path().to_string_lossy(),
            ],
        )?;
    }
    if replace {
        file.persist(path)
    } else {
        file.persist_noclobber(path)
    }
    .map_err(|e| io(e.error))?;
    Ok(())
}

fn mac_job(
    run: Runner<'_>,
    dir: &Path,
    agent: &str,
    bundle: &Path,
    exe: &Path,
) -> Result<String, String> {
    if launchd::runs_daemon(run, dir, agent, bundle)? {
        // An existing job can have its own conditions for starting.
        return Ok(String::new());
    }
    let label = launchd::label_for(agent);
    let plist = dir.join(format!("{label}.plist"));
    let service = Service::new(run, &label, plist.clone())?;
    if plist.exists() || service.loaded(run) {
        return Err(format!(
            "{label} is already in use; check {}",
            plist.display()
        ));
    }
    let log = bundle.join("state/daemon.log");
    let job = json!({
        "Label": label, "ProgramArguments": [exe, "up", "--foreground", "--bundle", bundle],
        "ProcessType": launchd::PROCESS_TYPE, "RunAtLoad": true, "KeepAlive": true,
        "StandardOutPath": log, "StandardErrorPath": log,
    });
    write_job(&plist, &job.to_string(), Some(run), false)?;
    service.loadable(run)?;
    Ok(" Installed a LaunchAgent for the next login.".to_string())
}

/// systemd expands specifiers and variables even inside double quotes.
pub(crate) fn unit_path(path: &Path) -> Result<String, String> {
    let path = path.to_str().ok_or("a service path isn't UTF-8")?;
    if path.chars().any(char::is_control) {
        return Err("a service path has control characters".into());
    }
    Ok(path
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$"))
}

fn unit(home: &Path, agent: &str) -> (String, PathBuf) {
    let name = format!("ouro-v2-daemon-{}.service", unit_agent(agent));
    let file = home.join(".config/systemd/user").join(&name);
    (name, file)
}

fn definition(bundle: &Path, exe: &Path) -> Result<String, String> {
    // Keep the separate restart process alive when it stops this daemon. The lane suffix
    // also lets `restart` recognize this as the same daemon a plain `up` would start.
    Ok(format!(
        "[Unit]\nDescription=Ouro agent\n\n[Service]\nExecStart=\"{}\" up --foreground --bundle \"{}\" --lane outward\nRestart=on-failure\nKillMode=process\n\n[Install]\nWantedBy=default.target\n",
        unit_path(exe)?,
        unit_path(bundle)?
    ))
}

fn fragment(run: Runner<'_>, name: &str) -> Result<String, String> {
    run(
        "systemctl",
        &["--user", "show", "--property=FragmentPath", "--value", name],
    )
}

pub(crate) fn check_available(run: Runner<'_>, name: &str, file: &Path) -> Result<(), String> {
    let path = match fragment(run, name) {
        Ok(path) => path,
        Err(why) => {
            let state = run(
                "systemctl",
                &["--user", "show", "--property=LoadState", "--value", name],
            )?;
            return if state.trim() == "not-found" {
                Ok(())
            } else {
                Err(why)
            };
        }
    };
    if !path.trim().is_empty() && Path::new(path.trim()) != file {
        return Err(format!(
            "another job uses {name}; check `systemctl --user cat {name}`"
        ));
    }
    Ok(())
}

pub(crate) fn check_unit(run: Runner<'_>, name: &str, file: &Path) -> Result<(), String> {
    let loaded = fragment(run, name)?;
    if Path::new(loaded.trim()) != file {
        return Err(format!(
            "systemd isn't using {}; check `systemctl --user cat {name}`",
            file.display()
        ));
    }
    Ok(())
}

fn linger(run: Runner<'_>) -> Result<(), String> {
    let uid = run("id", &["-u"])?;
    let enabled = || {
        run(
            "loginctl",
            &["show-user", uid.trim(), "--property=Linger", "--value"],
        )
        .is_ok_and(|answer| answer.trim() == "yes")
    };
    if !enabled() {
        run(
            "loginctl",
            &["--no-ask-password", "enable-linger", uid.trim()],
        )?;
        if !enabled() {
            return Err("loginctl didn't confirm lingering".into());
        }
    }
    Ok(())
}

fn linux_job(
    run: Runner<'_>,
    home: &Path,
    agent: &str,
    bundle: &Path,
    exe: &Path,
    running: bool,
) -> Result<(Option<String>, String), String> {
    let (name, file) = unit(home, agent);
    let text = definition(bundle, exe)?;
    let enabled = || run("systemctl", &["--user", "is-enabled", &name]).is_ok();
    let new = !file.try_exists().map_err(|e| e.to_string())?;
    if new {
        check_available(run, &name, &file)?;
        write_job(&file, &text, None, false)?;
    } else if fs::read_to_string(&file).map_err(|e| e.to_string())? != text {
        return Err(format!(
            "{} already runs a different command",
            file.display()
        ));
    }
    let enable = new || !enabled();
    if enable {
        run("systemctl", &["--user", "daemon-reload"])?;
    }
    check_unit(run, &name, &file)?;
    if enable {
        run("systemctl", &["--user", "enable", &name])?;
    }
    if !running {
        run("systemctl", &["--user", "start", &name])?;
    }
    let when = match linger(run) {
        // Not "at boot": Windows starts without starting the Linux inside it.
        Ok(()) => "when Linux starts".to_string(),
        Err(why) => {
            format!(
                "at login only ({why}); to have it start whenever Linux does, run `loginctl enable-linger`"
            )
        }
    };
    Ok((
        Some(name.clone()),
        format!(" systemd starts {name} {when}."),
    ))
}

/// Where Windows keeps what one account starts when it signs in. Writing here needs no administrator, and Task Manager
/// lists it under Startup apps, where the person can turn it off.
#[cfg(windows)]
const AT_SIGN_IN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

// Windows ignores a longer command there:
// https://learn.microsoft.com/en-us/windows/win32/setupapi/run-and-runonce-registry-keys
#[cfg(any(windows, test))]
const LONGEST_COMMAND: usize = 260;

#[cfg(any(windows, test))]
fn quoted(path: &Path) -> Result<String, String> {
    let text = path.to_str().ok_or("a path isn't Unicode")?;
    // cmd replaces %NAME% even inside quotes.
    if text.contains(['%', '"']) || text.chars().any(char::is_control) {
        return Err(format!("Windows can't start {text} from its startup list"));
    }
    // A backslash before the closing quote would make the quote part of the path.
    Ok(format!("\"{}\"", text.trim_end_matches(['\\', '/'])))
}

/// The end of the command, which says whose it is.
#[cfg(any(windows, test))]
fn starts_bundle(bundle: &Path) -> Result<String, String> {
    Ok(format!(" up --bundle {}", quoted(bundle)?))
}

/// A plain `up`, in a minimized window that closes once the daemon answers.
#[cfg(any(windows, test))]
fn sign_in_command(bundle: &Path, exe: &Path) -> Result<String, String> {
    let command = format!(
        "cmd.exe /d /c start \"\" /min {}{}",
        quoted(exe)?,
        starts_bundle(bundle)?
    );
    if command.encode_utf16().count() > LONGEST_COMMAND {
        return Err(format!(
            "Windows starts nothing whose command is longer than {LONGEST_COMMAND} characters, and this one is: {command}"
        ));
    }
    Ok(command)
}

/// Windows paths differ only in case when they are the same.
#[cfg(any(windows, test))]
fn is_for(command: &str, bundle: &Path) -> Result<bool, String> {
    let ours = starts_bundle(bundle)?.to_lowercase();
    Ok(command.to_lowercase().ends_with(&ours))
}

/// The program a command from `sign_in_command` starts: what its second pair of quotes holds.
#[cfg(any(windows, test))]
fn program(command: &str) -> Option<&str> {
    command.split('"').nth(3)
}

#[cfg(windows)]
fn windows_job(key: &str, agent: &str, bundle: &Path, exe: &Path) -> Result<String, String> {
    let name = format!("ouro-v2.{agent}");
    let command = sign_in_command(bundle, exe)?;
    let list = windows_registry::CURRENT_USER
        .create(key)
        .map_err(|e| format!("can't open the startup list: {e}"))?;
    let mut there = String::new();
    if list.get_type(&name).is_ok() {
        there = list
            .get_string(&name)
            .unwrap_or_else(|_| "something that isn't a command".into());
        if there.eq_ignore_ascii_case(&command) {
            return Ok(String::new());
        }
        if !is_for(&there, bundle)? {
            return Err(format!(
                "`{name}` in the startup list holds something else: {there}. If nothing needs that, remove it with `reg delete \"HKCU\\{key}\" /v \"{name}\" /f`"
            ));
        }
    }
    // A test build run once must not take over from the installed program.
    if program(&there).is_some_and(|p| Path::new(p).exists()) {
        return Ok(String::new());
    }
    list.set_string(&name, &command)
        .map_err(|e| format!("can't add `{name}` to the startup list: {e}"))?;
    Ok(" Windows starts it when you sign in; Task Manager lists it under Startup apps.".into())
}

#[cfg(windows)]
fn listed(key: &str, agent: &str, bundle: &Path) -> bool {
    windows_registry::CURRENT_USER
        .open(key)
        .and_then(|list| list.get_string(format!("ouro-v2.{agent}")))
        .is_ok_and(|there| is_for(&there, bundle).unwrap_or(false))
}

/// Whether Windows starts this agent when its person signs in.
#[cfg(windows)]
pub(crate) fn at_sign_in(agent: &str, bundle: &Path) -> bool {
    listed(AT_SIGN_IN, agent, bundle)
}

#[cfg(not(windows))]
pub(crate) fn at_sign_in(_: &str, _: &Path) -> bool {
    false
}

#[cfg(windows)]
fn other_job(agent: &str, bundle: &Path, exe: &Path) -> Result<String, String> {
    windows_job(AT_SIGN_IN, agent, bundle, exe)
}

#[cfg(not(windows))]
fn other_job(_: &str, _: &Path, _: &Path) -> Result<String, String> {
    Ok(String::new())
}

/// The bundle a unit written from [`definition`] runs, whichever copy of `ouro-v2` wrote it.
fn unit_bundle(text: &str) -> Option<PathBuf> {
    let (_, rest) = text.split_once("\" up --foreground --bundle \"")?;
    let (escaped, _) = rest.split_once("\" --lane outward\n")?;
    let mut path = String::new();
    let mut chars = escaped.chars();
    while let Some(c) = chars.next() {
        // `unit_path` puts one of these before each character it escapes.
        path.push(match c {
            '\\' | '%' | '$' => chars.next()?,
            c => c,
        });
    }
    Some(path.into())
}

/// Only the unit we installed for this bundle. Leave it enabled for the next boot.
pub(crate) fn stop(agent: &str, bundle: &Path) -> Result<Option<String>, String> {
    if !cfg!(target_os = "linux") || !valid_name(agent) {
        return Ok(None);
    }
    let Some(home) = crate::user_home_dir() else {
        return Ok(None);
    };
    let (name, file) = unit(&home, agent);
    if !file.try_exists().map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = fs::read_to_string(&file).map_err(|e| e.to_string())?;
    if unit_bundle(&text).is_none_or(|theirs| real(&theirs) != real(bundle)) {
        return Ok(None);
    }
    stop_unit(&launchd::system, &name, &file)
}

/// The unit, if it was running or on its way to. One that failed waits a moment before systemd
/// starts it again, and that wait isn't `active`.
fn stop_unit(run: Runner<'_>, name: &str, file: &Path) -> Result<Option<String>, String> {
    let show = ["--user", "show", "--property=ActiveState", "--value", name];
    let state = match run("systemctl", &show) {
        Ok(state) => state,
        Err(_) => {
            // A shell from `su` or cron may not know where this user's systemd is.
            let folder = format!("/run/user/{}", run("id", &["-u"])?.trim());
            if !Path::new(&folder).join("systemd/private").exists() {
                // An interrupted install may have left only a file and a detached daemon.
                return Ok(None);
            }
            let there = format!("XDG_RUNTIME_DIR={folder}");
            let run = |program: &str, args: &[&str]| {
                run("env", &[&[there.as_str(), program][..], args].concat())
            };
            let state = run("systemctl", &show).map_err(|why| {
                format!(
                    "nothing was stopped, because systemd, which runs {name}, didn't answer: {why}"
                )
            })?;
            return stop_known(&run, name, file, &state);
        }
    };
    stop_known(run, name, file, &state)
}

fn stop_known(
    run: Runner<'_>,
    name: &str,
    file: &Path,
    state: &str,
) -> Result<Option<String>, String> {
    let idle = matches!(state.trim(), "" | "inactive" | "failed");
    match check_unit(run, name, file) {
        Err(_) if idle => return Ok(None),
        checked => checked?,
    }
    // Even an idle one: it may have been between two tries when it was asked.
    run("systemctl", &["--user", "stop", name])?;
    Ok((!idle).then(|| name.to_string()))
}

/// The installed systemd unit, if any, and what to tell the caller. `launchd::start` loads
/// a Mac's plist as usual, including any job that was written before an interrupted `up`.
pub(crate) fn prepare(agent: &str, bundle: &Path, running: bool) -> (Option<String>, String) {
    let keep = || {
        let home = crate::user_home_dir().ok_or("no home directory")?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        if cfg!(target_os = "macos") {
            let said = mac_job(
                &launchd::system,
                &launchd::agents_dir(),
                agent,
                bundle,
                &exe,
            )?;
            Ok((None, said))
        } else if cfg!(target_os = "linux") {
            linux_job(&launchd::system, &home, agent, bundle, &exe, running)
        } else {
            Ok((None, other_job(agent, bundle, &exe)?))
        }
    };
    keep().unwrap_or_else(|why: String| {
        (
            None,
            format!(
                " Couldn't confirm automatic startup: {why}. Retry `ouro-v2 up {}`.",
                crate::shortest_name(bundle)
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn windows_runs_a_plain_up_at_sign_in() {
        let exe = Path::new(r"C:\Users\José & co\.local\bin\ouro-v2.exe");
        let bundle = Path::new(r"C:\Users\José & co\AgentBundles\My agent.ouro");
        assert_eq!(
            sign_in_command(bundle, exe).unwrap(),
            r#"cmd.exe /d /c start "" /min "C:\Users\José & co\.local\bin\ouro-v2.exe" up --bundle "C:\Users\José & co\AgentBundles\My agent.ouro""#
        );
        let why = sign_in_command(Path::new(r"C:\100%PATH%\a.ouro"), exe).unwrap_err();
        assert!(why.contains("can't start"), "{why}");
        let long = format!(r"C:\{}\a.ouro", "x".repeat(200));
        let why = sign_in_command(Path::new(&long), exe).unwrap_err();
        assert!(why.contains("longer than 260"), "{why}");
    }

    #[test]
    fn a_startup_command_names_its_agent_however_the_path_was_typed() {
        let exe = Path::new(r"C:\bin\ouro-v2.exe");
        let typed = Path::new(r"C:\Agents\Ada.ouro\");
        let command = sign_in_command(typed, exe).unwrap();
        assert!(
            command.ends_with(r#"up --bundle "C:\Agents\Ada.ouro""#),
            "{command}"
        );
        assert_eq!(program(&command), exe.to_str());
        assert_eq!(program(""), None);
        for same in [r"C:\Agents\Ada.ouro", r"c:\agents\ada.ouro\"] {
            assert!(is_for(&command, Path::new(same)).unwrap(), "{same}");
        }
        for other in [r"D:\Agents\Ada.ouro", r"C:\Agents\Ada.ouro.old"] {
            assert!(!is_for(&command, Path::new(other)).unwrap(), "{other}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_startup_follows_its_agent_and_replaces_nothing_else() {
        // A key of this test's own, so nothing here starts at sign-in.
        let key = format!(r"Software\Ouro-test-{}", std::process::id());
        let dir = tempfile::tempdir().unwrap();
        let (old, exe) = (
            dir.path().join("ouro-v2.exe"),
            dir.path().join("b/ouro-v2.exe"),
        );
        let (ours, other) = (dir.path().join("Ada.ouro"), dir.path().join("b/Ada.ouro"));
        let typed = PathBuf::from(format!("{}\\", ours.display()));
        assert!(!listed(&key, "Ada", &ours));
        let said = windows_job(&key, "Ada", &ours, &old).unwrap();
        assert!(said.contains("when you sign in"), "{said}");
        assert_eq!(windows_job(&key, "Ada", &typed, &old).unwrap(), "");
        assert!(listed(&key, "Ada", &typed) && !listed(&key, "Ada", &other));

        std::fs::write(&old, "").unwrap();
        assert_eq!(windows_job(&key, "Ada", &ours, &exe).unwrap(), "");
        let there = windows_registry::CURRENT_USER.open(&key).unwrap();
        let there = there.get_string("ouro-v2.Ada").unwrap();
        assert_eq!(there, sign_in_command(&ours, &old).unwrap());
        std::fs::remove_file(&old).unwrap();

        let said = windows_job(&key, "Ada", &ours, &exe).unwrap();
        assert!(said.contains("when you sign in"), "{said}");
        let why = windows_job(&key, "Ada", &other, &exe).unwrap_err();
        assert!(why.contains("reg delete"), "{why}");
        let list = windows_registry::CURRENT_USER.create(&key).unwrap();
        let there = list.get_string("ouro-v2.Ada").unwrap();
        assert_eq!(there, sign_in_command(&ours, &exe).unwrap());

        list.set_u32("ouro-v2.Bo", 7).unwrap();
        let why = windows_job(&key, "Bo", &dir.path().join("Bo.ouro"), &exe).unwrap_err();
        assert!(why.contains("isn't a command"), "{why}");
        assert_eq!(list.get_u32("ouro-v2.Bo").unwrap(), 7);
        drop(list);
        windows_registry::CURRENT_USER.remove_tree(&key).unwrap();
    }
}
