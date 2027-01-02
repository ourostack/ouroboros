//! The LaunchAgent an agent's daemon runs under, and the one way it is restarted.
//!
//! A reload is always `bootout` then `bootstrap`, which reads the plist and the program afresh.
//! `kickstart -k` keeps what launchd first loaded, and on a binary replaced since then it can
//! leave the job refusing to start.
//!
//! A daemon cannot reload the job it runs in, because the `bootout` ends it first. So
//! [`submit_restart`] hands the reload to a launchd job of its own. The daemon submits it
//! (`POST /v1/actions/restart`), since the sandbox an agent's commands run in may not.

use ouro_core::exec::OutputOnceEnded;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

mod sense;
pub use sense::restart_sense;
pub(crate) use sense::{recover_missing, recover_silent};

/// Tries at each launchd step: a `bootstrap` right after a `bootout` often fails once.
pub const TRIES: u32 = 30;

/// The launchd process type a daemon, its senses and its [`start_job`]s run as. Without one, macOS runs a job behind
/// every app and build: on a busy Mac it woke up to 95 ms late, and as this type under 3 ms.
pub const PROCESS_TYPE: &str = "Interactive";

/// The label v1's `ouro up` and updater own.
pub const V1_LABEL: &str = "bot.ouro.daemon";

/// The label an agent's `ouro-v2` daemon runs under.
pub fn label_for(agent: &str) -> String {
    format!("bot.ouro.v2.{agent}")
}

/// The command that restarts `bundle`'s daemon and senses, or starts a stopped daemon.
pub fn restart_command(bundle: &Path) -> String {
    let agent = ouro_core::ouro_cli::agent_word(bundle);
    format!("`ouro-v2 restart --agent {agent}`")
}

/// `ProgramArguments` from a plist converted to JSON (`plutil -convert json`).
pub fn plist_arguments(json_text: &str) -> Option<Vec<String>> {
    let value: Value = serde_json::from_str(json_text).ok()?;
    program_arguments(&value)
}

/// The argument list when the caller also needs other fields from the plist.
pub fn program_arguments(value: &Value) -> Option<Vec<String>> {
    value["ProgramArguments"]
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// A native v2 executable name, including the versioned copies kept by older installs.
pub fn native_program(program: &Path) -> Option<&str> {
    let name = program
        .file_name()?
        .to_str()?
        .strip_suffix(".exe")
        .unwrap_or(program.file_name()?.to_str()?);
    (name == "ouro"
        || name == "ouro-v2"
        || name.strip_prefix("ouro-v2-").is_some_and(|version| {
            version
                .parse::<semver::Version>()
                .is_ok_and(|version| version.pre.is_empty() && version.build.is_empty())
        }))
    .then_some(name)
}

/// The bundle named by the arguments, or an invalid/ambiguous selector.
fn selector_argument<'a>(args: &'a [String], flag: &str) -> Result<Option<&'a str>, ()> {
    let mut found = None;
    for (i, arg) in args.iter().enumerate() {
        let value = if arg == flag {
            Some(args.get(i + 1).ok_or(())?.as_str())
        } else {
            arg.strip_prefix(flag)
                .and_then(|rest| rest.strip_prefix('='))
        };
        if let Some(value) = value {
            if value.is_empty() || value.starts_with('-') || found.is_some() {
                return Err(());
            }
            found = Some(value);
        }
    }
    Ok(found)
}

fn bundle_argument(args: &[String]) -> Result<Option<&str>, ()> {
    selector_argument(args, "--bundle")
}

fn names_this_agent(args: &[String], bundle: &Path) -> bool {
    match selector_argument(args, "--agent") {
        Ok(None) => true,
        Ok(Some(agent)) => {
            let agent = agent.trim().strip_suffix(".ouro").unwrap_or(agent.trim());
            bundle.file_stem().is_some_and(|name| name == agent)
                || std::fs::read_to_string(bundle.join("agent.json"))
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .is_some_and(|config| config["name"] == agent)
        }
        Err(()) => false,
    }
}

/// Whether the arguments start a native v2 daemon, not v1's `ouro up` or a check.
fn daemon_arguments(program: &Path, args: &[String]) -> bool {
    native_program(program).is_some_and(|name| {
        args.first().is_some_and(|a| a == "up")
            && !args
                .iter()
                .any(|a| a == "--check" || a.starts_with("--check="))
            && (name != "ouro" || args.iter().any(|a| a == "--foreground"))
    })
}

/// Whether `args` run the native daemon for the bundle at `bundle`.
pub fn runs_this_agent(args: &[String], bundle: &Path) -> bool {
    let Some(program) = args.first() else {
        return false;
    };
    if !daemon_arguments(Path::new(program), &args[1..]) || !names_this_agent(args, bundle) {
        return false;
    }
    match bundle_argument(&args[1..]) {
        Ok(Some(path)) => same_folder(Path::new(path), bundle),
        // Older v2 plists relied on their own label and working directory. `ouro up` does not.
        Ok(None) => native_program(Path::new(program)) != Some("ouro"),
        Err(()) => false,
    }
}

/// Whether both paths name one folder, through symlinks too.
fn same_folder(a: &Path, b: &Path) -> bool {
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    a == b || real(a).is_some_and(|a| Some(a) == real(b))
}

/// On disk v1's label is shared, so only an explicit bundle identifies its owner.
pub fn plist_runs_agent(label: &str, args: &[String], bundle: &Path) -> bool {
    (label != V1_LABEL || matches!(bundle_argument(args), Ok(Some(_))))
        && runs_this_agent(args, bundle)
}

/// Runs a program and answers its output, or why it failed.
pub type Runner<'a> = &'a dyn Fn(&str, &[&str]) -> Result<String, String>;

pub fn system(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output_once_ended()
        .map_err(|e| format!("can't run `{program}`: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    // A program can fail without a word.
    let why = String::from_utf8_lossy(&out.stderr);
    let why = match why.trim() {
        "" => out.status.to_string(),
        said => said.to_string(),
    };
    Err(format!("`{program} {}` failed: {why}", args.join(" ")))
}

/// A LaunchAgent that can be reloaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub domain: String,
    pub label: String,
    pub plist: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum GuiError {
    #[error("no graphical login for {0}; retry after this user logs in to the Mac's desktop: {1}")]
    NoLogin(String, String),
    #[error("could not check {0}: {1}")]
    CheckFailed(String, String),
}

/// The user's launchd desktop domain, not a promise that a child can register a GUI app.
pub fn check_gui(run: Runner<'_>, domain: &str) -> Result<(), GuiError> {
    run("launchctl", &["print", domain]).map(drop).map_err(|e| {
        // The second is macOS's answer for a user who has processes here but no desktop.
        let missing = [
            "Could not find domain for user gui:",
            "Domain does not support specified action",
        ];
        if missing.iter().any(|said| e.contains(said)) {
            GuiError::NoLogin(domain.into(), e)
        } else {
            GuiError::CheckFailed(domain.into(), e)
        }
    })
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

    pub fn loaded(&self, run: Runner<'_>) -> bool {
        run("launchctl", &["print", &self.target()]).is_ok()
    }

    /// The command its plist runs, once it can be read.
    pub fn command(&self, run: Runner<'_>) -> Option<Vec<String>> {
        let plist = self.plist.to_string_lossy();
        plist_arguments(&run("plutil", &["-convert", "json", "-o", "-", &plist]).ok()?)
    }

    /// The command launchd has loaded for it, which an edited plist doesn't change until a reload, and
    /// how long its process has run, to the second.
    pub fn running(&self, run: Runner<'_>) -> Option<(Vec<String>, Duration)> {
        let printed = run("launchctl", &["print", &self.target()]).ok()?;
        let mut lines = printed.lines().map(str::trim);
        let pid = lines.clone().find_map(|l| l.strip_prefix("pid = "))?;
        lines.find(|l| *l == "arguments = {")?;
        let command = lines.take_while(|l| *l != "}").map(String::from).collect();
        let etime = run("ps", &["-o", "etime=", "-p", pid]).ok()?;
        // `[[days-]hours:]minutes:seconds`.
        let (days, clock) = etime.trim().split_once('-').unwrap_or(("0", etime.trim()));
        let seconds = clock.split(':').try_fold(0, |sum: u64, part| {
            part.parse::<u64>().ok().map(|part| sum * 60 + part)
        })?;
        let age = Duration::from_secs(days.parse::<u64>().ok()? * 86_400 + seconds);
        Some((command, age))
    }

    /// Whether launchd would load this job again once it is booted out.
    pub fn loadable(&self, run: Runner<'_>) -> Result<(), String> {
        check_gui(run, &self.domain).map_err(|e| format!("can't load {}: {e}", self.label))?;
        let disabled = run("launchctl", &["print-disabled", &self.domain])?;
        let named = format!("\"{}\" => ", self.label);
        let state = disabled.lines().find_map(|l| l.trim().strip_prefix(&named));
        if matches!(state, Some("disabled" | "true")) {
            return Err(format!(
                "{} is disabled, so launchd would not load it again; `launchctl enable {}` allows it",
                self.label,
                self.target()
            ));
        }
        Ok(())
    }

    /// Boots the job out, waits until launchd has let it go, and loads its plist again. One that
    /// launchd would not load again is left as it is.
    pub fn reload(&self, run: Runner<'_>, pause: Duration) -> Result<(), String> {
        self.loadable(run)?;
        let gone = self.unload(run, pause);
        self.load(run, pause, gone)
    }

    /// Boots the job out and waits for it to go; whether it went.
    pub fn unload(&self, run: Runner<'_>, pause: Duration) -> bool {
        let target = self.target();
        // Fails when it isn't loaded, which is where this is going.
        let _ = run("launchctl", &["bootout", &target]);
        for _ in 0..TRIES {
            if run("launchctl", &["print", &target]).is_err() {
                return true;
            }
            std::thread::sleep(pause);
        }
        false
    }

    /// Loads the job's plist, which `gone` says it was unloaded for. A plist with no process type
    /// is given [`PROCESS_TYPE`] first, so people are answered before builds run.
    pub fn load(&self, run: Runner<'_>, pause: Duration, gone: bool) -> Result<(), String> {
        let target = self.target();
        let plist = self.plist.to_string_lossy();
        // It fails when the plist names a type, which stays. One it can't write still loads, and
        // the doctor says what is missing.
        let insert = ["-insert", "ProcessType", "-string", PROCESS_TYPE, &plist];
        let _ = run("plutil", &insert);
        let mut last = Ok(());
        for _ in 0..TRIES {
            last = run("launchctl", &["bootstrap", &self.domain, &plist]).map(drop);
            // It also fails when something else loaded the job after it had gone.
            if last.is_ok() || (gone && run("launchctl", &["print", &target]).is_ok()) {
                return Ok(());
            }
            std::thread::sleep(pause);
        }
        last
    }
}

/// The loaded LaunchAgents that run a `sense-<id>` for the bundle at `bundle`, by id: the program
/// is `sense-<id>` and its `--sense-socket` is the bundle's.
pub fn senses(run: Runner<'_>, agents_dir: &Path, bundle: &Path) -> Vec<(String, Service)> {
    let all = defined_senses(run, agents_dir, bundle).into_iter();
    all.filter(|(_, service)| service.loaded(run)).collect()
}

/// [`senses`], loaded or not.
pub fn defined_senses(run: Runner<'_>, agents_dir: &Path, bundle: &Path) -> Vec<(String, Service)> {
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

/// The daemons running on `bundle`, whoever started them, by pid with their command lines: the
/// native v2 `up` processes that name it. One that names its bundle no full way counts when it is
/// `described`, the pid in the bundle's `daemon.json`.
pub fn daemons(run: Runner<'_>, bundle: &Path, described: Option<u32>) -> Vec<(String, String)> {
    let listed = run("ps", &["-axww", "-o", "pid=,comm="]).unwrap_or_default();
    // The process's executable, not a name mentioned in a shell's command line.
    let programs: Vec<(&str, &str)> = pid_lines(&listed)
        .filter(|(_, program)| native_program(Path::new(program)).is_some())
        .collect();
    if programs.is_empty() {
        return Vec::new();
    }
    // One `ps` for them all: on a busy Mac each takes about half a second.
    let pids: Vec<&str> = programs.iter().map(|(pid, _)| *pid).collect();
    let asked = ["-ww", "-p", &pids.join(","), "-o", "pid=,command="];
    let commands = run("ps", &asked).unwrap_or_default();
    let commands: HashMap<&str, &str> = pid_lines(&commands).collect();
    let daemon = |(pid, program): (&str, &str)| {
        let command = *commands.get(pid)?;
        let args = match command.strip_prefix(program) {
            Some(rest) => rest.strip_prefix(" up")?,
            // Linux lists a program by its name alone, however it was started.
            None => {
                let (path, args) = command.split_once(" up")?;
                (Path::new(path).file_name()? == program).then_some(args)?
            }
        };
        if !(args.is_empty() || args.starts_with(' ')) || args.contains(" --check") {
            return None;
        }
        // ps flattens argv: keep selector values whole, including spaces, up to the next flag.
        let mut words = vec!["up".to_string()];
        for flag in args.split(" --").skip(1) {
            match flag.split_once([' ', '=']) {
                Some((name, value)) => {
                    words.push(format!("--{name}"));
                    words.push(value.to_string());
                }
                None => words.push(format!("--{flag}")),
            }
        }
        if !daemon_arguments(Path::new(program), &words) || !names_this_agent(&words, bundle) {
            return None;
        }
        let named = bundle_argument(&words)
            .ok()?
            .map(|path| Path::new(path.trim()));
        let ours = match named {
            Some(path) if path.is_absolute() => same_folder(path, bundle),
            _ => described.is_some_and(|known| known.to_string() == pid),
        };
        ours.then(|| (pid.to_string(), command.to_string()))
    };
    programs.into_iter().filter_map(daemon).collect()
}

/// The lines of a `ps` that lists a pid and one thing more, as the two.
fn pid_lines(listed: &str) -> impl Iterator<Item = (&str, &str)> {
    let lines = listed.lines().filter_map(|l| l.trim().split_once(' '));
    lines.map(|(pid, rest)| (pid, rest.trim()))
}

/// This user's LaunchAgents folder.
pub fn agents_dir() -> PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    Path::new(&home).join("Library/LaunchAgents")
}

/// The LaunchAgent whose plist runs `agent`'s daemon, whether launchd has it loaded, and the
/// command it runs. A loaded one comes before one that is only on disk.
fn defined(
    run: Runner<'_>,
    agents_dir: &Path,
    agent: &str,
    bundle: &Path,
) -> Result<Option<(Service, bool, Vec<String>)>, String> {
    let own = label_for(agent);
    let mut found = Vec::new();
    for label in [own.as_str(), V1_LABEL] {
        let plist = agents_dir.join(format!("{label}.plist"));
        let path = plist.to_string_lossy();
        let args = run("plutil", &["-convert", "json", "-o", "-", &path])
            .ok()
            .and_then(|text| plist_arguments(&text))
            .unwrap_or_default();
        if plist_runs_agent(label, &args, bundle) {
            let service = Service::new(run, label, plist)?;
            let loaded = service.loaded(run);
            found.push((service, loaded, args));
        }
    }
    found.sort_by_key(|(_, loaded, _)| !loaded);
    Ok(found.into_iter().next())
}

/// Whether launchd would load `service`, and `up --check` says the program it starts with `args`
/// would run. macOS can kill a new program's first start and allow its next one
/// (ourostack/ouroboros#4090), so a check that was killed is asked once more.
fn would_start(run: Runner<'_>, service: &Service, args: &[String]) -> Result<(), String> {
    service.loadable(run)?;
    let mut check: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    check.push("--check");
    if check.contains(&"--allow-env") {
        // Its credential may be in the plist's environment, which this process does not have.
        check.push("--synthetic");
    }
    match run(&args[0], &check) {
        Err(e) if e.contains("failed: signal: 9") => run(&args[0], &check),
        said => said,
    }
    .map(drop)
}

/// Whether a LaunchAgent runs `agent`'s daemon, loaded or not.
pub fn runs_daemon(
    run: Runner<'_>,
    agents_dir: &Path,
    agent: &str,
    bundle: &Path,
) -> Result<bool, String> {
    defined(run, agents_dir, agent, bundle).map(|found| found.is_some())
}

/// Whether launchd starts `agent`'s daemon again once it is stopped: a LaunchAgent runs it, and is
/// loaded or can be. It asks nothing of the agent, whose database a frozen daemon may hold.
pub fn starts(
    run: Runner<'_>,
    agents_dir: &Path,
    agent: &str,
    bundle: &Path,
) -> Result<bool, String> {
    match defined(run, agents_dir, agent, bundle)? {
        Some((service, false, _)) => service.loadable(run).map(|()| true),
        found => Ok(found.is_some()),
    }
}

/// The LaunchAgent that runs `agent`'s daemon and the program it starts, once that program would
/// start again, so nothing is stopped that would not come back.
pub fn find(
    run: Runner<'_>,
    agents_dir: &Path,
    agent: &str,
    bundle: &Path,
) -> Result<(Service, String), String> {
    let (service, _, args) = defined(run, agents_dir, agent, bundle)?.ok_or_else(|| {
        format!(
            "no LaunchAgent in {} runs `ouro-v2` for {}; restart it with whatever starts it on this machine",
            agents_dir.display(),
            bundle.display()
        )
    })?;
    would_start(run, &service, &args)?;
    Ok((service, args[0].clone()))
}

/// Unloads the LaunchAgent that runs `agent`'s daemon, which stops the daemon, and answers its
/// label; `None` when none is loaded. While it is loaded, launchd starts a stopped daemon again,
/// and so does a restart under way, which goes first. [`start`] and the next login load it.
pub fn stop(
    run: Runner<'_>,
    agents_dir: &Path,
    agent: &str,
    bundle: &Path,
    pause: Duration,
) -> Result<Option<String>, String> {
    let Some((service, was_loaded, _)) = defined(run, agents_dir, agent, bundle)? else {
        return Ok(None);
    };
    let mut had_it = was_loaded;
    end_restarts_whole(run, agents_dir, agent, bundle, pause)?;
    loop {
        // A restart that just ended may have loaded it only now.
        had_it |= service.loaded(run);
        if had_it && !service.unload(run, pause) {
            return Err(format!(
                "launchd still has {} loaded, so it would start the daemon again; `launchctl bootout {}` says why",
                service.label,
                service.target()
            ));
        }
        // The hourly update may have asked for a restart just before the unload.
        if !end_restarts_whole(run, agents_dir, agent, bundle, pause)? {
            return Ok(had_it.then_some(service.label));
        }
    }
}

/// [`end_restarts`], bringing back a sense that one had taken away and not yet brought back.
fn end_restarts_whole(
    run: Runner<'_>,
    agents_dir: &Path,
    agent: &str,
    bundle: &Path,
    pause: Duration,
) -> Result<bool, String> {
    let any = end_restarts(run, agent, pause)?;
    if any {
        for (_, sense) in defined_senses(run, agents_dir, bundle) {
            if !sense.loaded(run) && sense.loadable(run).is_ok() {
                let _ = sense.load(run, pause, true);
            }
        }
    }
    Ok(any)
}

/// Whether [`stop`] stopped `agent`: its LaunchAgent is there and not loaded, and no restart is
/// about to load it.
pub fn stopped(run: Runner<'_>, agents_dir: &Path, agent: &str, bundle: &Path) -> bool {
    // In this order: a restart leaves the list only once the job is loaded again.
    restarts(run, agent).is_empty()
        && matches!(
            defined(run, agents_dir, agent, bundle),
            Ok(Some((_, false, _)))
        )
}

/// Whether a restart of `agent` is under way, which lasts until its new daemon answers and
/// its job has reloaded the senses.
pub fn restarting(run: Runner<'_>, agent: &str) -> bool {
    !restarts(run, agent).is_empty()
}

/// The labels of `agent`'s restarts under way ([`submit_restart`]).
fn restarts(run: Runner<'_>, agent: &str) -> Vec<String> {
    let prefix = restart_jobs(agent);
    let listed = run("launchctl", &["list"]).unwrap_or_default();
    let labels = listed.lines().filter_map(|l| l.split_whitespace().last());
    let ours = labels.filter(|label| label.starts_with(&prefix));
    ours.map(str::to_string).collect()
}

/// Removes `agent`'s [`restarts`] and waits for them to go; whether there were any.
fn end_restarts(run: Runner<'_>, agent: &str, pause: Duration) -> Result<bool, String> {
    let mut jobs = restarts(run, agent);
    if jobs.is_empty() {
        return Ok(false);
    }
    for job in &jobs {
        let _ = run("launchctl", &["remove", job]);
    }
    for _ in 0..TRIES {
        jobs = restarts(run, agent);
        if jobs.is_empty() {
            return Ok(true);
        }
        std::thread::sleep(pause);
    }
    Err(format!(
        "a restart is under way that would start the daemon again, and launchd still has it; `launchctl remove {}` says why",
        jobs.join(" ")
    ))
}

/// Has launchd start `agent`'s daemon, loading its LaunchAgent when it isn't, and answers its
/// label; `None` when no LaunchAgent runs this agent.
pub fn start(
    run: Runner<'_>,
    agents_dir: &Path,
    agent: &str,
    bundle: &Path,
    pause: Duration,
) -> Result<Option<String>, String> {
    let Some((service, loaded, args)) = defined(run, agents_dir, agent, bundle)? else {
        return Ok(None);
    };
    if !loaded {
        would_start(run, &service, &args)?;
        service.load(run, pause, true)?;
    }
    // launchd can hold a job loaded without running it. Without `-k` this leaves a running one be.
    // Whatever it answers the job is launchd's now, so a second daemon must not start beside it.
    let _ = run("launchctl", &["kickstart", &service.target()]);
    Ok(Some(service.label))
}

/// The launchd job that replaces `agent`'s daemon started at `old`. Each daemon has its own, so
/// a restart asked of a new daemon is not lost in the end of the one that started it.
pub fn restart_job(agent: &str, old: u64) -> String {
    format!("{}{old}", restart_jobs(agent))
}

/// What the labels of `agent`'s restart jobs start with.
fn restart_jobs(agent: &str) -> String {
    format!("{}.restart.", label_for(agent))
}

/// Where that job writes what it did.
pub fn restart_log(bundle: &Path) -> PathBuf {
    bundle.join("state/restart.log")
}

/// Has launchd run `command` as the job `label`, writing to `log`, unless it has that job already;
/// whether this started it. launchd runs it again whenever it exits, until the job removes itself
/// with `launchctl remove`.
///
/// `launchctl submit` does this in one step, but can't name a process type, so macOS ran the job
/// behind every build: a restart that takes 2 seconds left the agent off for nearly 5 minutes.
fn start_job(run: Runner<'_>, label: &str, log: &Path, command: &[&str]) -> Result<bool, String> {
    if run("launchctl", &["list", label]).is_ok() {
        return Ok(false);
    }
    let job = json!({
        "Label": label,
        "ProgramArguments": command,
        "KeepAlive": true,
        "ProcessType": PROCESS_TYPE,
        "StandardOutPath": log,
        "StandardErrorPath": log,
    });
    // launchd reads it once, below, so it goes when this returns. In the LaunchAgents folder the
    // next login would run the job again.
    let failed = |e: std::io::Error| format!("can't write the plist of {label}: {e}");
    let plist = tempfile::Builder::new()
        .suffix(".plist")
        .tempfile()
        .map_err(failed)?;
    std::fs::write(plist.path(), job.to_string()).map_err(failed)?;
    let path = plist.path().to_string_lossy();
    run("plutil", &["-convert", "xml1", &path])?;
    let domain = format!("gui/{}", run("id", &["-u"])?.trim());
    match run("launchctl", &["bootstrap", &domain, &path]) {
        Ok(_) => Ok(true),
        // Someone else started it since the look above.
        Err(_) if run("launchctl", &["print", &format!("{domain}/{label}")]).is_ok() => Ok(false),
        Err(e) => Err(e),
    }
}

/// Starts the launchd job that replaces the daemon started at `old`, unless one is under way.
pub fn submit_restart(
    run: Runner<'_>,
    agents_dir: &Path,
    agent: &str,
    bundle: &Path,
    old: u64,
) -> Result<(), String> {
    let (_, program) = find(run, agents_dir, agent, bundle)?;
    let (root, old_text) = (bundle.to_string_lossy(), old.to_string());
    let command = [
        &*program,
        "restart",
        "--bundle",
        &root,
        "--replacing",
        &old_text,
    ];
    let job = restart_job(agent, old);
    start_job(run, &job, &restart_log(bundle), &command).map(drop)
}

/// The launchd job that updates this machine's `ouro-v2` at a lull: one for every agent, since
/// they share the binaries it replaces.
pub const UPDATE_JOB: &str = "bot.ouro.v2.auto-update";

/// The process launchd runs [`UPDATE_JOB`] in now, if it runs. One asked for over ssh is in the
/// user's domain instead of the desktop's.
pub fn update_pid(run: Runner<'_>) -> Option<u32> {
    let uid = run("id", &["-u"]).ok()?;
    ["gui", "user"].iter().find_map(|domain| {
        let job = format!("{domain}/{}/{UPDATE_JOB}", uid.trim());
        let text = run("launchctl", &["print", &job]).ok()?;
        text.lines()
            .find_map(|l| l.trim().strip_prefix("pid = "))
            .and_then(|pid| pid.parse().ok())
    })
}

/// Where that job writes what it did, in the bundle of the agent that started it.
pub fn update_log(bundle: &Path) -> PathBuf {
    bundle.join("state/auto-update.log")
}

/// Starts the job that waits for a lull and then installs a newer release
/// (`ouro-v2 update --at-lull`), with the program `agent`'s LaunchAgent starts, unless the job
/// is under way. Answers whether it started one. launchd starts the job again each time it ends,
/// until the job removes itself because updates are off or on hold.
pub fn submit_update(
    run: Runner<'_>,
    agents_dir: &Path,
    agent: &str,
    bundle: &Path,
) -> Result<bool, String> {
    let plist = agents_dir.join(format!("{}.plist", label_for(agent)));
    // This is asked every minute, and starting a program is slow on a busy Mac.
    let args = plist
        .exists()
        .then(|| {
            run(
                "plutil",
                &["-convert", "json", "-o", "-", &plist.to_string_lossy()],
            )
            .ok()
        })
        .flatten()
        .and_then(|text| plist_arguments(&text))
        .filter(|args| runs_this_agent(args, bundle))
        .ok_or_else(|| {
            format!(
                "no LaunchAgent in {} runs `ouro-v2` for {}",
                agents_dir.display(),
                bundle.display()
            )
        })?;
    let root = bundle.to_string_lossy();
    let command = [&*args[0], "update", "--at-lull", "--bundle", &root];
    start_job(run, UPDATE_JOB, &update_log(bundle), &command)
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn either_native_name_identifies_only_the_intended_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("Ada.ouro");
        let root = bundle.to_string_lossy();
        for program in [
            "ouro",
            "ouro-v2",
            "ouro-v2-2.0.37",
            "ouro.exe",
            "ouro-v2.exe",
        ] {
            let args = [program, "up", "--foreground", "--bundle", &root].map(String::from);
            assert!(runs_this_agent(&args, &bundle), "{program}");
            assert!(!runs_this_agent(&args, &dir.path().join("Bea.ouro")));
            for name in ["Ada", "Ada.ouro"] {
                let named: Vec<String> = args
                    .iter()
                    .cloned()
                    .chain(["--agent", name].map(String::from))
                    .collect();
                assert!(
                    plist_runs_agent("bot.ouro.v2.Ada", &named, &bundle),
                    "{named:?}"
                );
                let no_bundle = [program, "up", "--foreground", "--agent", name].map(String::from);
                if program.starts_with("ouro-v2") {
                    assert!(
                        plist_runs_agent("bot.ouro.v2.Ada", &no_bundle, &bundle),
                        "{no_bundle:?}"
                    );
                }
            }
        }
        for words in [
            vec!["ouro", "up", "--bundle", &root],
            vec!["node", "ouro", "up", "--foreground", "--bundle", &root],
            vec!["ouro-other", "up", "--foreground", "--bundle", &root],
            vec!["ouro-v20", "up", "--foreground", "--bundle", &root],
            vec!["ouro-v2-helper", "up", "--foreground", "--bundle", &root],
            vec![
                "ouro-v2-2.0.37-helper",
                "up",
                "--foreground",
                "--bundle",
                &root,
            ],
            vec!["ouro-v2-2.0.37.1", "up", "--foreground", "--bundle", &root],
            vec!["ouro", "status", "--foreground", "--bundle", &root],
            vec!["ouro", "up", "--foreground", "--bundle"],
            vec!["ouro", "up", "--foreground", "--bundle", "--check"],
            vec!["ouro", "up", "--foreground", "--bundle", &root, "--check"],
            vec![
                "ouro",
                "up",
                "--foreground",
                "--bundle",
                &root,
                "--bundle",
                &root,
            ],
            vec![
                "ouro",
                "up",
                "--foreground",
                "--bundle",
                &root,
                "--agent",
                "Bea",
            ],
            vec!["ouro-v2", "up", "--agent", "Bea"],
            vec!["ouro-v2", "up", "--agent"],
        ] {
            let args: Vec<String> = words.into_iter().map(String::from).collect();
            assert!(!runs_this_agent(&args, &bundle), "{args:?}");
        }
    }
}

// Unix only: the paths and programs here are a Mac's.
#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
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
                // The plist of a job started here, which is gone once it has started.
                "plutil" if args[1] == "xml1" => {
                    let job = std::fs::read_to_string(args[2]).unwrap();
                    calls.borrow_mut().push(job);
                    Ok(String::new())
                }
                "plutil" => plists
                    .iter()
                    .find(|(label, _)| call.ends_with(&format!("/{label}.plist")))
                    .map(|(_, args)| json!({"ProgramArguments": args}).to_string())
                    .ok_or_else(|| "no such file".into()),
                "launchctl" => Ok(String::new()),
                _ => Ok(String::new()),
            }
        }
    }

    const UP: [&str; 5] = ["/x/ouro-v2", "up", "--foreground", "--bundle", BUNDLE];

    /// The plist of the one job `calls` started, which launchd was given and nothing keeps.
    fn started_job(calls: &RefCell<Vec<String>>) -> Value {
        let calls = calls.borrow();
        let plist = calls.last().unwrap();
        let plist = plist.strip_prefix("launchctl bootstrap gui/501 ").unwrap();
        assert!(!Path::new(plist).exists(), "{plist}");
        assert!(!calls.iter().any(|c| c.contains("launchctl submit")));
        let jobs: Vec<Value> = calls
            .iter()
            .filter_map(|c| serde_json::from_str(c).ok())
            .collect();
        assert_eq!(jobs.len(), 1, "{calls:?}");
        jobs[0].clone()
    }

    fn submit(run: Runner<'_>) -> Result<(), String> {
        let bundle = Path::new(BUNDLE);
        submit_restart(run, Path::new("/agents"), "slugger", bundle, 100)
    }

    /// A folder with slugger's LaunchAgent, whose content the fake `plutil` gives.
    fn agents_folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bot.ouro.v2.slugger.plist"), "").unwrap();
        dir
    }

    #[test]
    fn an_agent_without_a_launch_agent_starts_no_program_to_learn_that() {
        let dir = tempfile::tempdir().unwrap();
        let run = |program: &str, _: &[&str]| -> Result<String, String> { panic!("ran {program}") };
        let none = submit_update(&run, dir.path(), "slugger", Path::new(BUNDLE));
        assert!(none.unwrap_err().contains("no LaunchAgent"));
    }

    #[test]
    fn an_update_job_starts_once_with_the_agents_own_program() {
        let calls: RefCell<Vec<String>> = RefCell::default();
        let plists = [("bot.ouro.v2.slugger", UP.to_vec())];
        let folder = agents_folder();
        let agents = folder.path();
        let submit = |fails: &[&str]| {
            calls.borrow_mut().clear();
            submit_update(
                &mac(&plists, fails, &calls),
                agents,
                "slugger",
                Path::new(BUNDLE),
            )
        };
        assert_eq!(submit(&["launchctl list"]), Ok(true));
        let log = "/b/slugger.ouro/state/auto-update.log";
        assert_eq!(
            started_job(&calls),
            json!({
                "Label": "bot.ouro.v2.auto-update",
                "ProgramArguments": ["/x/ouro-v2", "update", "--at-lull", "--bundle", BUNDLE],
                "KeepAlive": true,
                "ProcessType": "Interactive",
                "StandardOutPath": log,
                "StandardErrorPath": log,
            })
        );
        assert_eq!(submit(&[]), Ok(false), "one under way is left to finish");
        assert!(!calls.borrow().iter().any(|c| c.contains("bootstrap")));
        let other = submit_update(
            &mac(&plists, &[], &calls),
            agents,
            "slugger",
            Path::new("/b/other.ouro"),
        );
        assert!(other.unwrap_err().contains("no LaunchAgent"));
    }

    #[test]
    fn restart_and_update_keep_either_native_program_and_its_bundle() {
        let agents = agents_folder();
        for program in ["/x/ouro", "/x/ouro-v2"] {
            let calls = RefCell::default();
            let up = [program, "up", "--foreground", "--bundle", BUNDLE];
            let plists = [("bot.ouro.v2.slugger", up.to_vec())];
            let run = mac(&plists, &["launchctl list"], &calls);
            submit(&run).unwrap();
            assert_eq!(
                started_job(&calls)["ProgramArguments"],
                json!([program, "restart", "--bundle", BUNDLE, "--replacing", "100"])
            );
            calls.borrow_mut().clear();
            assert_eq!(
                submit_update(&run, agents.path(), "slugger", Path::new(BUNDLE)),
                Ok(true)
            );
            assert_eq!(
                started_job(&calls)["ProgramArguments"],
                json!([program, "update", "--at-lull", "--bundle", BUNDLE])
            );
        }
    }

    #[test]
    fn either_native_process_is_found_without_matching_mentions_or_other_agents() {
        for program in ["ouro", "ouro-v2", "ouro-v2-2.0.37"] {
            let path = format!("/x y/{program}");
            let ours = format!("{path} up --foreground --bundle {BUNDLE}");
            let relative = format!("{path} up --foreground --bundle ../slugger.ouro");
            let other = format!("{path} up --foreground --bundle /b/other.ouro");
            let check = format!("{path} up --foreground --bundle {BUNDLE} --check");
            let mentioned = format!("/bin/sh -c {ours}");
            let v1 = format!("node ouro up --bundle {BUNDLE}");
            let not_daemon = format!("{path} run-turn --message up --bundle {BUNDLE}");
            let missing = format!("{path} up --foreground --bundle");
            let duplicate = format!("{ours} --bundle {BUNDLE}");
            let prefixed = format!("{path}-helper up --foreground --bundle {BUNDLE}");
            let commands = [
                &ours,
                &relative,
                &other,
                &check,
                &mentioned,
                &v1,
                &not_daemon,
                &missing,
                &duplicate,
                &prefixed,
            ];
            let run = |_: &str, args: &[&str]| match args[0] {
                "-axww" => Ok(format!(
                    "1 {path}\n2 {path}\n3 {path}\n4 {path}\n5 /bin/sh\n6 node\n7 {path}\n8 {path}\n9 {path}\n10 {path}-helper\n"
                )),
                _ => Ok(commands
                    .iter()
                    .enumerate()
                    .map(|(i, command)| format!("{} {command}\n", i + 1))
                    .collect()),
            };
            assert_eq!(
                daemons(&run, Path::new(BUNDLE), None),
                vec![("1".into(), ours.clone())]
            );
            assert_eq!(daemons(&run, Path::new(BUNDLE), Some(2)).len(), 2);
            for pid in 3..=10 {
                assert_eq!(
                    daemons(&run, Path::new(BUNDLE), Some(pid)),
                    vec![("1".into(), ours.clone())],
                    "{pid}: {}",
                    commands[pid as usize - 1]
                );
            }
        }
    }

    #[test]
    fn either_native_process_keeps_agent_and_bundle_names_with_spaces() {
        let bundle = Path::new("/b/Ada Lovelace.ouro");
        for program in ["ouro", "ouro-v2"] {
            for (root, described) in [
                ("/b/Ada Lovelace.ouro", None),
                ("../Ada Lovelace.ouro", Some(7)),
            ] {
                let command = format!(
                    "/x/{program} up --foreground --bundle {root} --agent Ada Lovelace.ouro"
                );
                let run = |_: &str, args: &[&str]| match args[0] {
                    "-axww" => Ok(format!("7 /x/{program}\n")),
                    _ => Ok(format!("7 {command}\n")),
                };
                assert_eq!(
                    daemons(&run, bundle, described),
                    vec![("7".into(), command)]
                );
            }
        }
    }

    #[test]
    fn a_restart_is_started_once_as_a_job_of_its_own_ahead_of_builds() {
        let calls = RefCell::default();
        let plists = [("bot.ouro.v2.slugger", UP.to_vec())];
        submit(&mac(&plists, &["launchctl list"], &calls)).unwrap();
        let log = "/b/slugger.ouro/state/restart.log";
        assert_eq!(
            started_job(&calls),
            json!({
                "Label": "bot.ouro.v2.slugger.restart.100",
                "ProgramArguments": [
                    "/x/ouro-v2", "restart", "--bundle", BUNDLE, "--replacing", "100"
                ],
                // It is run again until it removes itself.
                "KeepAlive": true,
                "ProcessType": "Interactive",
                "StandardOutPath": log,
                "StandardErrorPath": log,
            })
        );
        calls.borrow_mut().clear();
        submit(&mac(&plists, &[], &calls)).unwrap();
        assert!(!calls.borrow().iter().any(|c| c.contains("bootstrap")));
    }

    #[test]
    fn a_job_someone_else_started_since_the_look_is_under_way() {
        let calls = RefCell::default();
        let plists = [("bot.ouro.v2.slugger", UP.to_vec())];
        let agents = agents_folder();
        let start = |fails: &[&str]| {
            submit_update(
                &mac(&plists, fails, &calls),
                agents.path(),
                "slugger",
                Path::new(BUNDLE),
            )
        };
        assert_eq!(start(&["launchctl list", "bootstrap"]), Ok(false));
        let e = start(&["launchctl list", "bootstrap", "launchctl print"]).unwrap_err();
        assert!(e.contains("launchctl bootstrap gui/501"), "{e}");
    }

    #[test]
    fn nothing_is_submitted_for_a_job_that_would_not_come_back() {
        let calls = RefCell::default();
        let own = [("bot.ouro.v2.slugger", UP.to_vec())];
        // v1's label with no bundle named could be any agent's.
        let shared = [(V1_LABEL, UP[..3].to_vec())];
        for (run, why) in [
            (
                &mac(&shared, &[], &calls) as Runner<'_>,
                "no LaunchAgent in",
            ),
            (
                &mac(&own, &["/x/ouro-v2 up"], &calls),
                "up --foreground --bundle /b/slugger.ouro --check` failed",
            ),
        ] {
            let e = submit(run).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
        assert!(!calls.borrow().iter().any(|c| c.contains("bootstrap")));
    }

    /// macOS has killed a program at its first start and let its next one run
    /// (ourostack/ouroboros#4090).
    #[cfg(unix)]
    #[test]
    fn a_check_that_macos_kills_once_does_not_stop_a_restart() {
        let own = [("bot.ouro.v2.slugger", UP.to_vec())];
        let restart = |kills: usize| {
            let calls = RefCell::default();
            let mac = mac(&own, &[], &calls);
            let checks = std::cell::Cell::new(0);
            let done = submit(&|program, args| {
                if args.last() != Some(&"--check") {
                    return mac(program, args);
                }
                checks.set(checks.get() + 1);
                if checks.get() <= kills {
                    return system("/bin/sh", &["-c", "kill -9 $$"]);
                }
                Ok(String::new())
            });
            (done, checks.get())
        };
        assert_eq!(restart(0), (Ok(()), 1));
        assert_eq!(restart(1), (Ok(()), 2));
        let (done, checks) = restart(2);
        assert!(done.unwrap_err().contains("signal: 9"));
        assert_eq!(checks, 2);
    }

    #[test]
    fn the_daemons_of_a_bundle_are_found_in_the_process_list() {
        let bundle = "/h/AgentBundles/me.ouro";
        let ours = [
            "/x y/ouro-v2 up --foreground --bundle /h/AgentBundles/me.ouro/ --lane inner",
            "ouro-v2 up --bundle /h/AgentBundles/me.ouro",
        ];
        let described = "ouro-v2 up --bundle ../me.ouro";
        let others = [
            "zsh -c ouro-v2 up --bundle /h/AgentBundles/me.ouro",
            "ouro-v2 run-turn --bundle /h/AgentBundles/me.ouro --message clean up the list",
            "ouro-v2 restart --bundle /h/AgentBundles/me.ouro",
            "ouro-v2 update --bundle /h/AgentBundles/me.ouro",
            "ouro-v2 up --bundle /h/AgentBundles/me.ouro --check",
            "ouro-v2 up --bundle /h/AgentBundles/me.ouro copy.ouro",
            "ouro-v2 up --bundle /h/AgentBundles/me.ouro.old --lane inner",
            "ouro-v2 up",
        ];
        let all: Vec<&str> = [&ours[..], &[described], &others[..]].concat();
        let looks = std::cell::Cell::new(0);
        let run = |_: &str, args: &[&str]| match args {
            [_, _, "pid=,comm="] => {
                let program = |c: &str| match c.find("ouro-v2") {
                    Some(at) if !c.starts_with("zsh") => c[..at + 7].to_string(),
                    _ => "/bin/zsh".to_string(),
                };
                let lines = all.iter().enumerate();
                Ok(lines
                    .map(|(n, c)| format!("  {n} {}\n", program(c)))
                    .collect())
            }
            [_, "-p", pids, ..] => {
                looks.set(looks.get() + 1);
                let lines = pids.split(',').map(|pid| pid.parse::<usize>().unwrap());
                Ok(lines.map(|n| format!("  {n} {}\n", all[n])).collect())
            }
            _ => Err("not asked".into()),
        };
        let found = |known| {
            let found = daemons(&run, Path::new(bundle), known);
            found.into_iter().map(|(_, c)| c).collect::<Vec<_>>()
        };
        assert_eq!(found(None), ours);
        assert_eq!(looks.get(), 1, "one `ps` reads every command line");
        assert_eq!(
            found(Some(2)),
            all[..3],
            "`daemon.json` settles a relative path"
        );
        // A `daemon.json` left behind may name a pid that is another program's now.
        for pid in 3..10 {
            assert_eq!(found(Some(pid)), ours, "{}", all[pid as usize]);
        }
    }

    #[test]
    fn a_daemon_started_through_a_link_to_the_bundle_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link.ouro");
        let bundle = dir.path().join("me.ouro");
        std::fs::create_dir(&bundle).unwrap();
        std::os::unix::fs::symlink(&bundle, &link).unwrap();
        let run = |_: &str, args: &[&str]| match args[0] {
            "-axww" => Ok("7 ouro-v2\n".to_string()),
            _ => Ok(format!("7 ouro-v2 up --bundle {}\n", link.display())),
        };
        assert_eq!(daemons(&run, &bundle, None).len(), 1);
        assert_eq!(daemons(&run, dir.path(), None).len(), 0);
    }

    #[test]
    fn a_daemon_linux_lists_by_name_alone_is_found_by_its_full_command() {
        let found = |command: &'static str| {
            let run = |_: &str, args: &[&str]| match args[0] {
                "-axww" => Ok("7 ouro-v2\n".to_string()),
                _ => Ok(format!("7 {command}\n")),
            };
            daemons(&run, Path::new(BUNDLE), None).len()
        };
        assert_eq!(
            found("/home/u/.local/bin/ouro-v2 up --foreground --bundle /b/slugger.ouro"),
            1
        );
        assert_eq!(
            found("/bin/other up --foreground --bundle /b/slugger.ouro"),
            0
        );
    }

    #[test]
    fn a_stopped_daemons_job_is_unloaded_so_launchd_leaves_it_stopped() {
        let calls: RefCell<Vec<String>> = RefCell::default();
        let loaded = std::cell::Cell::new(true);
        let plists = [("bot.ouro.v2.slugger", UP.to_vec())];
        let stop = |lets_go: bool| {
            calls.borrow_mut().clear();
            let mac = mac(&plists, &["--check", "print-disabled"], &calls);
            let run = |program: &str, args: &[&str]| {
                let answer = mac(program, args)?;
                match args {
                    ["bootout", _] if lets_go => loaded.set(false),
                    ["print", target] if target.contains("slugger") && !loaded.get() => {
                        return Err("not loaded".into());
                    }
                    _ => {}
                }
                Ok(answer)
            };
            let bundle = Path::new(BUNDLE);
            super::stop(
                &run,
                Path::new("/agents"),
                "slugger",
                bundle,
                Duration::ZERO,
            )
        };
        assert!(stop(false).unwrap_err().contains("still has"));
        // A daemon that could not start again is stopped all the same.
        assert_eq!(stop(true), Ok(Some("bot.ouro.v2.slugger".into())));
        assert_eq!(stop(true), Ok(None), "it is not loaded any more");
        assert!(!calls.borrow().iter().any(|c| c.contains("bootout")));
    }

    #[test]
    fn a_restart_under_way_cannot_start_a_stopped_daemon_again() {
        let plists = [("bot.ouro.v2.slugger", UP.to_vec())];
        let job = "bot.ouro.v2.slugger.restart.100";
        let (restarting, loaded) = (std::cell::Cell::new(true), std::cell::Cell::new(false));
        let calls: RefCell<Vec<String>> = RefCell::default();
        let asked_late = std::cell::Cell::new(false);
        let mac = mac(&plists, &[], &calls);
        let stop = |lets_go: bool| {
            let run = |program: &str, args: &[&str]| {
                let answer = mac(program, args)?;
                match args {
                    ["list"] if restarting.get() => {
                        return Ok(format!(
                            "PID\tStatus\tLabel\n7\t0\t{job}\n-\t0\tbot.ouro.v2.slug.restart.5\n"
                        ));
                    }
                    ["remove", label] => {
                        assert_eq!(*label, job, "only its own");
                        // The restart had taken the job away, and brings it back as it goes.
                        if lets_go {
                            restarting.set(false);
                            loaded.set(true);
                        }
                    }
                    ["bootout", _] => {
                        loaded.set(false);
                        restarting.set(asked_late.replace(false));
                    }
                    ["print", target] if target.contains("slugger") && !loaded.get() => {
                        return Err("not loaded".into());
                    }
                    _ => {}
                }
                Ok(answer)
            };
            let (agents, bundle) = (Path::new("/agents"), Path::new(BUNDLE));
            assert_eq!(super::restarting(&run, "slugger"), restarting.get());
            super::stop(&run, agents, "slugger", bundle, Duration::ZERO)
        };
        assert!(stop(false).unwrap_err().contains(job));
        assert_eq!(stop(true), Ok(Some("bot.ouro.v2.slugger".into())));
        assert!(!loaded.get() && !restarting.get());
        loaded.set(true);
        asked_late.set(true);
        assert_eq!(stop(true), Ok(Some("bot.ouro.v2.slugger".into())));
        assert!(
            !loaded.get() && !restarting.get(),
            "one asked for during it"
        );
    }

    #[test]
    fn stopping_a_restart_brings_back_the_sense_it_had_taken_away() {
        let dir = tempfile::tempdir().unwrap();
        let sense = dir.path().join("teams.plist");
        std::fs::write(&sense, "").unwrap();
        let job = "bot.ouro.v2.slugger.restart.100";
        let (restarting, bootstraps) = (std::cell::Cell::new(true), RefCell::new(Vec::new()));
        let run = |program: &str, args: &[&str]| -> Result<String, String> {
            let last = *args.last().unwrap_or(&"");
            let words = match program {
                "id" => return Ok("501".into()),
                "plutil" if last.ends_with("teams.plist") => vec![
                    "/bin/sense-teams".to_string(),
                    "--sense-socket".into(),
                    format!("{BUNDLE}/state/sense.sock"),
                ],
                "plutil" if last.ends_with("bot.ouro.v2.slugger.plist") => {
                    UP.map(str::to_string).to_vec()
                }
                "plutil" => return Err("no such file".into()),
                _ => match args {
                    ["list"] if restarting.get() => return Ok(format!("7\t0\t{job}\n")),
                    ["remove", _] => {
                        restarting.set(false);
                        return Ok(String::new());
                    }
                    ["bootstrap", _, plist] => {
                        bootstraps.borrow_mut().push(plist.to_string());
                        return Ok(String::new());
                    }
                    ["print", target] if target.starts_with("gui/501/") => {
                        return Err("not loaded".into());
                    }
                    _ => return Ok(String::new()),
                },
            };
            Ok(json!({"Label": "ouro.teams", "ProgramArguments": words}).to_string())
        };
        let bundle = Path::new(BUNDLE);
        assert_eq!(
            super::stop(&run, dir.path(), "slugger", bundle, Duration::ZERO),
            Ok(None)
        );
        assert_eq!(*bootstraps.borrow(), [sense.to_string_lossy()]);
        assert!(super::stopped(&run, dir.path(), "slugger", bundle));
        restarting.set(true);
        assert!(!super::stopped(&run, dir.path(), "slugger", bundle));
    }

    #[cfg(unix)]
    #[test]
    fn a_plist_may_name_the_bundle_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real.ouro"), dir.path().join("link.ouro"));
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let args = ["ouro-v2", "up", "--bundle", real.to_str().unwrap()].map(str::to_string);
        assert!(runs_this_agent(&args, &link));
        assert!(!runs_this_agent(&args, dir.path()));
    }

    #[test]
    fn a_start_loads_the_agents_own_job_and_never_one_that_would_not_run() {
        let calls: RefCell<Vec<String>> = RefCell::default();
        let plists = [("bot.ouro.v2.slugger", UP.to_vec())];
        let start = |plists: &[(&str, Vec<&str>)], fails: &[&str]| {
            calls.borrow_mut().clear();
            let run = mac(plists, fails, &calls);
            let bundle = Path::new(BUNDLE);
            super::start(
                &run,
                Path::new("/agents"),
                "slugger",
                bundle,
                Duration::ZERO,
            )
        };
        let did = |what: &str| calls.borrow().iter().any(|c| c.contains(what));
        let label = Ok(Some("bot.ouro.v2.slugger".to_string()));
        let unloaded = "print gui/501/";

        assert_eq!(start(&plists, &[unloaded]), label);
        assert!(did("bootstrap gui/501 /agents/bot.ouro.v2.slugger.plist"));
        assert_eq!(start(&plists, &[]), label);
        assert!(!did("bootstrap"), "it is loaded already");
        assert!(did("kickstart gui/501/bot.ouro.v2.slugger"));

        assert!(start(&plists, &[unloaded, "--check"]).is_err());
        assert!(!did("bootstrap") && !did("kickstart"));
        assert_eq!(start(&[], &[]), Ok(None));
    }

    #[test]
    fn a_job_is_put_ahead_of_builds_before_it_loads_and_loads_even_if_that_fails() {
        for fails in [&[][..], &["-insert"]] {
            let calls: RefCell<Vec<String>> = RefCell::default();
            let run = mac(&[], fails, &calls);
            let service = Service::new(&run, "x", "/agents/x.plist".into()).unwrap();
            assert_eq!(service.load(&run, Duration::ZERO, true), Ok(()));
            assert_eq!(
                calls.borrow()[1..],
                [
                    "plutil -insert ProcessType -string Interactive /agents/x.plist",
                    "launchctl bootstrap gui/501 /agents/x.plist"
                ]
            );
        }
    }

    /// The real `plutil`: a plist gains the type once, and keeps one it already names.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_plist_that_names_its_own_process_type_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("x.plist");
        let path = plist.to_string_lossy();
        let run = |program: &str, args: &[&str]| match program {
            "launchctl" => Ok(String::new()),
            _ => system(program, args),
        };
        let service = Service::new(&run, "x", plist.clone()).unwrap();
        for (has, wants) in [("", PROCESS_TYPE), ("Standard", "Standard")] {
            let own = match has {
                "" => String::new(),
                own => format!("<key>ProcessType</key><string>{own}</string>"),
            };
            let text = format!("<plist version=\"1.0\"><dict>{own}</dict></plist>");
            std::fs::write(&plist, text).unwrap();
            for _ in 0..2 {
                service.load(&run, Duration::ZERO, true).unwrap();
                let read = system("plutil", &["-extract", "ProcessType", "raw", &path]);
                assert_eq!(read.unwrap().trim(), wants);
            }
        }
    }

    #[test]
    fn a_job_launchd_would_not_load_again_is_never_stopped() {
        let calls = RefCell::default();
        let own = [("bot.ouro.v2.slugger", UP.to_vec())];
        let answering = |says: &'static str| {
            let mac = mac(&own, &[], &calls);
            move |program: &str, args: &[&str]| match args[0] {
                "print-disabled" => Ok(says.to_string()),
                _ => mac(program, args),
            }
        };
        for says in ["disabled", "true"] {
            let says = format!("\t\"bot.ouro.v2.slugger\" => {says}\n");
            let e = submit(&answering(says.leak())).unwrap_err();
            assert!(
                e.contains("`launchctl enable gui/501/bot.ouro.v2.slugger`"),
                "{e}"
            );
        }
        submit(&answering("\t\"bot.ouro.v2.slugger\" => enabled\n")).unwrap();

        calls.borrow_mut().clear();
        let answers = |said: &'static str| {
            let (own, calls) = (&own, &calls);
            move |program: &str, args: &[&str]| match args {
                ["print", "gui/501"] => Err(said.to_string()),
                _ => mac(own, &[], calls)(program, args),
            }
        };
        let elsewhere = "Could not print domain: 125: Domain does not support specified action";
        let nobody = answers("Bad request.\nCould not find domain for user gui: 501");
        for run in [&answers(elsewhere), &nobody] {
            let e = submit(run).unwrap_err();
            assert!(e.contains("no graphical login for gui/501"), "{e}");
        }
        let service = Service::new(&nobody, "x", "/x.plist".into()).unwrap();
        assert!(service.reload(&nobody, Duration::ZERO).is_err());
        assert!(!calls.borrow().iter().any(|c| c.contains("bootout")));
    }

    #[test]
    fn a_denied_desktop_check_is_not_a_missing_login_or_a_launch_failure() {
        let calls = RefCell::default();
        let own = [("bot.ouro.v2.slugger", UP.to_vec())];
        let denied = |program: &str, args: &[&str]| match args {
            ["print", "gui/501"] => Err("Operation not permitted".into()),
            _ => mac(&own, &[], &calls)(program, args),
        };
        let e = submit(&denied).unwrap_err();
        assert!(e.contains("could not check gui/501"), "{e}");
        assert!(e.contains("Operation not permitted"), "{e}");
        assert!(!calls.borrow().iter().any(|c| c.contains("bootstrap")));

        let e = submit(&mac(
            &own,
            &["launchctl list", "plutil -convert xml1"],
            &calls,
        ))
        .unwrap_err();
        assert!(e.contains("plutil -convert xml1"), "{e}");
        assert!(!e.contains("login"), "{e}");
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
            let bundle = Path::new(BUNDLE);
            let found = find(&run, Path::new("/agents"), "slugger", bundle);
            found.unwrap().0.label
        };
        assert_eq!(label(&[]), "bot.ouro.v2.slugger");
        assert_eq!(label(&["print gui/501/bot.ouro.v2.slugger"]), V1_LABEL);
    }

    #[test]
    fn a_credential_in_the_plists_environment_is_not_called_missing() {
        let calls = RefCell::default();
        let args = [UP.to_vec(), vec!["--allow-env"]].concat();
        submit(&mac(&[("bot.ouro.v2.slugger", args)], &[], &calls)).unwrap();
        let checked = "--allow-env --check --synthetic";
        assert!(calls.borrow().iter().any(|c| c.ends_with(checked)));
    }

    #[test]
    fn a_job_something_else_loaded_after_the_bootout_counts_as_loaded() {
        let calls = RefCell::<Vec<String>>::default();
        let reload = |stays: bool| {
            calls.borrow_mut().clear();
            let run = |_: &str, args: &[&str]| {
                let looks = calls.borrow().iter().filter(|c| *c == "print").count();
                calls.borrow_mut().push(args[0].into());
                match args[0] {
                    "bootstrap" => Err("already loaded".to_string()),
                    "print" if args[1] != "gui/501" && looks == 1 && !stays => Err("gone".into()),
                    _ => Ok(String::new()),
                }
            };
            let service = Service {
                domain: "gui/501".into(),
                label: "x".into(),
                plist: "/x.plist".into(),
            };
            service.reload(&run, Duration::ZERO)
        };
        assert_eq!(reload(false), Ok(()));
        assert!(reload(true).is_err(), "the old process never left");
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
        assert!(system("false", &[]).unwrap_err().ends_with("status: 1"));
        assert!(system("/no/such", &[]).unwrap_err().contains("can't run"));
        assert!(agents_dir().ends_with("Library/LaunchAgents"));
    }
}
