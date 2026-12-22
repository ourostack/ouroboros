//! The LaunchAgent an agent's daemon runs under, and the one way it is restarted.
//!
//! A reload is always `bootout` then `bootstrap`, which reads the plist and the program afresh.
//! `kickstart -k` keeps what launchd first loaded, and on a binary replaced since then it can
//! leave the job refusing to start.
//!
//! A daemon cannot reload the job it runs in, because the `bootout` ends it first. So
//! [`submit_restart`] hands the reload to a launchd job of its own. The daemon submits it
//! (`POST /v1/actions/restart`), since the sandbox an agent's commands run in may not.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Tries at each launchd step: a `bootstrap` right after a `bootout` often fails once.
pub const TRIES: u32 = 30;

/// The label v1's `ouro up` and updater own.
pub const V1_LABEL: &str = "bot.ouro.daemon";

/// The label an agent's `ouro-v2` daemon runs under.
pub fn label_for(agent: &str) -> String {
    format!("bot.ouro.v2.{agent}")
}

/// `ProgramArguments` from a plist converted to JSON (`plutil -convert json`).
pub fn plist_arguments(json_text: &str) -> Option<Vec<String>> {
    let value: Value = serde_json::from_str(json_text).ok()?;
    value["ProgramArguments"]
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// Whether `args` run `ouro-v2` for the bundle at `bundle`.
pub fn runs_this_agent(args: &[String], bundle: &Path) -> bool {
    let program = args.first().map(|p| Path::new(p).file_name());
    let is_v2 = program
        .flatten()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("ouro-v2"));
    let bundle_arg = args
        .iter()
        .position(|a| a == "--bundle")
        .and_then(|i| args.get(i + 1));
    is_v2 && bundle_arg.is_none_or(|b| Path::new(b.trim_end_matches('/')) == bundle)
}

/// Runs a program and answers its output, or why it failed.
pub type Runner<'a> = &'a dyn Fn(&str, &[&str]) -> Result<String, String>;

pub fn system(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("can't run `{program}`: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    Err(format!(
        "`{program} {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

/// A LaunchAgent that can be reloaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub domain: String,
    pub label: String,
    pub plist: PathBuf,
}

impl Service {
    /// This user's LaunchAgent `label`, defined by `plist`.
    pub fn new(run: Runner<'_>, label: &str, plist: PathBuf) -> Result<Self, String> {
        Ok(Self {
            domain: format!("gui/{}", run("id", &["-u"])?.trim()),
            label: label.to_string(),
            plist,
        })
    }

    pub fn target(&self) -> String {
        format!("{}/{}", self.domain, self.label)
    }

    /// Boots the job out, waits until launchd has let it go, and loads its plist again.
    pub fn reload(&self, run: Runner<'_>, pause: Duration) -> Result<(), String> {
        let target = self.target();
        // Fails when it isn't loaded, which is where this is going.
        let _ = run("launchctl", &["bootout", &target]);
        for _ in 0..TRIES {
            if run("launchctl", &["print", &target]).is_err() {
                break;
            }
            std::thread::sleep(pause);
        }
        let plist = self.plist.to_string_lossy();
        let mut last = Ok(());
        for _ in 0..TRIES {
            last = run("launchctl", &["bootstrap", &self.domain, &plist]).map(drop);
            if last.is_ok() {
                break;
            }
            std::thread::sleep(pause);
        }
        last
    }
}

/// The loaded LaunchAgents that run a `sense-<id>` for the bundle at `bundle`, by id: the program
/// is `sense-<id>` and its `--sense-socket` is the bundle's.
pub fn senses(run: Runner<'_>, agents_dir: &Path, bundle: &Path) -> Vec<(String, Service)> {
    let socket = bundle.join("state/sense.sock");
    let sense = |plist: PathBuf| {
        let args = ["-convert", "json", "-o", "-", &plist.to_string_lossy()];
        let text = run("plutil", &args).ok()?;
        let args = plist_arguments(&text)?;
        let id = Path::new(args.first()?)
            .file_name()?
            .to_str()?
            .strip_prefix("sense-")?;
        args.windows(2)
            .find(|w| w[0] == "--sense-socket" && Path::new(&w[1]) == socket)?;
        let label = serde_json::from_str::<Value>(&text).ok()?["Label"]
            .as_str()?
            .to_string();
        let service = Service::new(run, &label, plist).ok()?;
        run("launchctl", &["print", &service.target()]).ok()?;
        Some((id.to_string(), service))
    };
    let files = std::fs::read_dir(agents_dir)
        .into_iter()
        .flatten()
        .flatten();
    files
        .map(|file| file.path())
        // A `.plist.bak` beside the real one holds the same label.
        .filter(|path| path.extension().is_some_and(|e| e == "plist"))
        .filter_map(sense)
        .collect()
}

/// This user's LaunchAgents folder.
pub fn agents_dir() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    Path::new(&home).join("Library/LaunchAgents")
}

/// The LaunchAgent that runs `agent`'s daemon and the program it starts, once that program is
/// seen to run and to know `restart`, so nothing is stopped that would not come back.
pub fn find(
    run: Runner<'_>,
    agents_dir: &Path,
    agent: &str,
    bundle: &Path,
) -> Result<(Service, String), String> {
    let own = label_for(agent);
    let mut found = Vec::new();
    for label in [own.as_str(), V1_LABEL] {
        let plist = agents_dir.join(format!("{label}.plist"));
        let path = plist.to_string_lossy();
        let args = run("plutil", &["-convert", "json", "-o", "-", &path])
            .ok()
            .and_then(|text| plist_arguments(&text))
            .unwrap_or_default();
        // v1's label is shared, so there the bundle has to be named.
        let named = label == own || args.iter().any(|a| a == "--bundle");
        if named && runs_this_agent(&args, bundle) {
            let service = Service::new(run, label, plist)?;
            let loaded = run("launchctl", &["print", &service.target()]).is_ok();
            found.push((!loaded, service, args[0].clone()));
        }
    }
    found.sort_by_key(|(unloaded, ..)| *unloaded);
    let (_, service, program) = found.into_iter().next().ok_or_else(|| {
        format!(
            "no LaunchAgent in {} runs `ouro-v2` for {}; restart it with whatever starts it on this machine",
            agents_dir.display(),
            bundle.display()
        )
    })?;
    match run(&program, &["help", "--json"]) {
        Ok(help) if help.contains("\"restart\"") => Ok((service, program)),
        Ok(_) => Err(format!(
            "nothing was stopped: {program} is a build without `restart`"
        )),
        Err(e) => Err(format!(
            "nothing was stopped: {program} does not start: {e}"
        )),
    }
}

/// The launchd job that restarts `agent`.
pub fn restart_job(agent: &str) -> String {
    format!("{}.restart", label_for(agent))
}

/// Where that job writes what it did.
pub fn restart_log(bundle: &Path) -> PathBuf {
    bundle.join("state/restart.log")
}

/// Starts the launchd job that replaces the daemon started at `old`, unless one is under way.
/// launchd runs a submitted job again whenever it exits, until the job removes itself.
pub fn submit_restart(
    run: Runner<'_>,
    agents_dir: &Path,
    agent: &str,
    bundle: &Path,
    old: u64,
) -> Result<(), String> {
    let (_, program) = find(run, agents_dir, agent, bundle)?;
    let job = restart_job(agent);
    if run("launchctl", &["list", &job]).is_ok() {
        return Ok(());
    }
    let log = restart_log(bundle);
    let (log, bundle) = (log.to_string_lossy(), bundle.to_string_lossy());
    let old = old.to_string();
    let args = [
        "submit",
        "-l",
        &job,
        "-o",
        &log,
        "-e",
        &log,
        "--",
        &program,
        "restart",
        "--bundle",
        &bundle,
        "--replacing",
        &old,
    ];
    run("launchctl", &args).map(drop)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    const BUNDLE: &str = "/b/slugger.ouro";

    /// Answers as a Mac whose LaunchAgents start `args`, by label, failing what `fails` names.
    fn mac<'a>(
        plists: &'a [(&'a str, Vec<&'a str>)],
        fails: &'a [&'a str],
        calls: &'a RefCell<Vec<String>>,
    ) -> impl Fn(&str, &[&str]) -> Result<String, String> + 'a {
        move |program, args| {
            let call = format!("{program} {}", args.join(" "));
            calls.borrow_mut().push(call.clone());
            if fails.iter().any(|f| call.contains(f)) {
                return Err(format!("`{call}` failed"));
            }
            match program {
                "id" => Ok("501\n".into()),
                "plutil" => plists
                    .iter()
                    .find(|(label, _)| call.ends_with(&format!("/{label}.plist")))
                    .map(|(_, args)| json!({"ProgramArguments": args}).to_string())
                    .ok_or_else(|| "no such file".into()),
                "launchctl" => Ok(String::new()),
                _ => Ok(r#"{"commands": [{"name": "restart"}]}"#.into()),
            }
        }
    }

    const UP: [&str; 5] = ["/x/ouro-v2", "up", "--foreground", "--bundle", BUNDLE];

    fn submit(run: Runner<'_>) -> Result<(), String> {
        submit_restart(run, Path::new("/agents"), "slugger", Path::new(BUNDLE), 100)
    }

    #[test]
    fn a_restart_is_submitted_once_as_a_job_of_its_own() {
        let calls = RefCell::default();
        let plists = [("bot.ouro.v2.slugger", UP.to_vec())];
        submit(&mac(&plists, &["launchctl list"], &calls)).unwrap();
        assert_eq!(
            calls.borrow().last().unwrap(),
            "launchctl submit -l bot.ouro.v2.slugger.restart -o /b/slugger.ouro/state/restart.log -e /b/slugger.ouro/state/restart.log -- /x/ouro-v2 restart --bundle /b/slugger.ouro --replacing 100"
        );
        calls.borrow_mut().clear();
        submit(&mac(&plists, &[], &calls)).unwrap();
        assert!(!calls.borrow().iter().any(|c| c.contains("submit")));
    }

    #[test]
    fn nothing_is_submitted_for_a_job_that_would_not_come_back() {
        let calls = RefCell::default();
        let own = [("bot.ouro.v2.slugger", UP.to_vec())];
        // v1's label with no bundle named could be any agent's.
        let shared = [(V1_LABEL, UP[..3].to_vec())];
        let old = |program: &str, args: &[&str]| match program {
            "/x/ouro-v2" => Ok(String::new()),
            _ => mac(&own, &[], &calls)(program, args),
        };
        for (run, why) in [
            (
                &mac(&shared, &[], &calls) as Runner<'_>,
                "no LaunchAgent in",
            ),
            (&mac(&own, &["/x/ouro-v2 help"], &calls), "does not start"),
            (&old, "a build without `restart`"),
        ] {
            let e = submit(run).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
        assert!(!calls.borrow().iter().any(|c| c.contains("submit")));
    }

    #[test]
    fn the_label_launchd_has_loaded_is_the_one_restarted() {
        let calls = RefCell::default();
        let both = [
            ("bot.ouro.v2.slugger", UP.to_vec()),
            (V1_LABEL, UP.to_vec()),
        ];
        let label = |fails: &[&str]| {
            let run = mac(&both, fails, &calls);
            let found = find(&run, Path::new("/agents"), "slugger", Path::new(BUNDLE));
            found.unwrap().0.label
        };
        assert_eq!(label(&[]), "bot.ouro.v2.slugger");
        assert_eq!(label(&["print gui/501/bot.ouro.v2.slugger"]), V1_LABEL);
    }

    #[test]
    fn a_bundles_senses_are_its_loaded_jobs_on_its_own_socket() {
        let dir = tempfile::tempdir().unwrap();
        let plist = |file: &str, label: &str, program: &str, socket: &str| {
            let args = [program, "--sense-socket", socket];
            let text = json!({"Label": label, "ProgramArguments": args}).to_string();
            std::fs::write(dir.path().join(file), text).unwrap();
        };
        let mine = "/b/slugger.ouro/state/sense.sock";
        plist("a.plist", "a2a", "/x/sense-a2a", mine);
        plist("a.plist.bak", "a2a", "/x/sense-a2a", mine);
        plist("off.plist", "off", "/x/sense-mail", mine);
        plist(
            "other.plist",
            "other",
            "/x/sense-voice",
            "/b/other.ouro/state/sense.sock",
        );
        plist("tool.plist", "tool", "/x/tool", mine);
        let run = |program: &str, args: &[&str]| match program {
            "plutil" => std::fs::read_to_string(args[4]).map_err(|e| e.to_string()),
            "launchctl" if args[1].ends_with("/off") => Err("not loaded".into()),
            _ => Ok("501".to_string()),
        };
        let found = senses(&run, dir.path(), Path::new(BUNDLE));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "a2a");
        assert_eq!(found[0].1.plist, dir.path().join("a.plist"));
        assert!(senses(&run, Path::new("/no/such"), Path::new(BUNDLE)).is_empty());
    }

    #[test]
    fn a_program_that_fails_or_is_missing_says_why() {
        assert_eq!(system("echo", &["hi"]).unwrap(), "hi\n");
        assert!(
            system("false", &[])
                .unwrap_err()
                .starts_with("`false ` failed")
        );
        assert!(system("/no/such", &[]).unwrap_err().contains("can't run"));
        assert!(agents_dir().ends_with("Library/LaunchAgents"));
    }
}
