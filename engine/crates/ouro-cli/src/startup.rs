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
        Ok(()) => "at boot".to_string(),
        Err(why) => {
            format!("at login only ({why}); for startup at boot run `loginctl enable-linger`")
        }
    };
    Ok((
        Some(name.clone()),
        format!(" systemd starts {name} {when}."),
    ))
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
            Ok((None, String::new()))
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
