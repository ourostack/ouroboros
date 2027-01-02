//! `ouro-v2 clone <remote>`: brings an agent to this computer from its git remote, starts it, and
//! lists what it could do on its other computers and can't here.
//!
//! It is one command to run again: a stop on the way, such as a locked vault, leaves the bundle
//! here, and the same command goes on from there. A folder that was there before is never changed
//! unless it came from the same remote, and a clone that turns out not to be an ouro-v2 agent
//! leaves nothing behind.

use crate::ax::{
    AxRef, NextStep, OutcomeBuilder, OutcomeState, Postcondition, TOOL_NAME, next_step,
};
use crate::backup_cli::reply;
use crate::memory_cli::shell_word;
use crate::restart_cli::{answering_since, wait};
use crate::{
    AgentResolveError, ExecResult, Parsed, Reached, SOON, Usage, absolute, agent_folders, arg,
    env_agent_home, execute, failure, flag, has, ouro_update, parse, resolve_agent_bundle,
    sense_connect, shortest_name, user_home_dir,
};
use ouro_daemon::Daemon;
use ouro_daemon::control_api::{ControlClient, read_descriptor};
use ouro_daemon::heart::copies;
use ouro_daemon::heart::git::{git_in, run_until};
use ouro_daemon::heart::launchd::{label_for, restart_log};
use ouro_vault::{AgentVault, VaultErrorKind};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// Where each copy of an agent on ouro-v2 leaves its notes on the remote. v1 never writes there.
const NOTES: &str = "refs/ouro/copies/";
/// 60 s: the #4135 session 12-27, above a slow sign-in to a git host; guess, not measured.
const REMOTE_ANSWERS: Duration = Duration::from_secs(60);
/// 30 min: the #4135 session 12-27, above a bundle of a few GB on a slow line; guess, not measured.
const FETCHED_WITHIN: Duration = Duration::from_secs(30 * 60);
/// 2 min: the #4135 session 12-27, what the daemon gives the vault (`copies::VAULT_LIMIT`); derived.
const VAULT_ANSWERS: Duration = Duration::from_secs(120);
/// 150 s: the #4135 session 12-27, the vault's 2 minutes and then a fetch of the notes; derived.
const SETTLED_WITHIN: Duration = Duration::from_secs(150);
/// 160 s: Copilot 2027-01-01, what a restart gives its parts: Desk 60, a turn's step 20, the old
/// daemon's stop 20, the new one's start 60; derived.
const RESTARTED_WITHIN: Duration = Duration::from_secs(160);

/// 30 min: two notes of a copy on its own (`copies::LONE_NOTE`); derived.
const STILL_RUNS: u64 = 30 * 60;

type Refused = Box<OutcomeBuilder>;

fn refuse<T>(code: &str, problem: impl Into<String>, fix: impl Into<String>) -> Result<T, Refused> {
    Err(Box::new(failure("clone", code, problem.into(), fix.into())))
}

fn git(dir: &Path, args: &[&str], limit: Duration) -> Result<String, String> {
    let mut c = git_in(dir);
    c.args(args);
    run_until(c, None, limit, &AtomicBool::new(false))
}

/// A folder on this computer, as git reads it: no scheme, and no `host:` before the first slash.
fn is_local(remote: &str) -> bool {
    let first = remote.split('/').next().unwrap_or_default();
    // `C:\agents\ada` on Windows.
    let drive = cfg!(windows) && first.chars().nth(1) == Some(':');
    !remote.contains("://") && (drive || !first.contains(':'))
}

/// `text`, a remote or what git said about one, without the password or token of any address in it.
fn without_secret(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(at) = rest.find("://") {
        let (scheme, address) = rest.split_at(at + 3);
        out += scheme;
        let ends = |c: char| c == '/' || c.is_whitespace() || "'\"`".contains(c);
        let host = address.find(ends).unwrap_or(address.len());
        out += &bare(scheme, &address[..host]);
        rest = &address[host..];
    }
    out + rest
}

/// `host`, as it stands after `scheme` in an address, without a password or token.
fn bare(scheme: &str, host: &str) -> String {
    let Some((who, host)) = host.rsplit_once('@') else {
        return host.to_string();
    };
    // A token can stand where the user does on the web; over ssh the user is part of the address.
    let web = scheme.ends_with("http://") || scheme.ends_with("https://");
    match who
        .split(':')
        .next()
        .filter(|user| !web && !user.is_empty())
    {
        Some(user) => format!("{user}@{host}"),
        None => host.to_string(),
    }
}

/// The address `remote` without its password or token, which can hold a quote or a space that
/// would end an address inside a sentence.
fn without_sign_in(remote: &str) -> String {
    let Some(at) = remote.find("://") else {
        return remote.to_string();
    };
    let (scheme, address) = remote.split_at(at + 3);
    let host = address.find('/').unwrap_or(address.len());
    format!(
        "{scheme}{}{}",
        bare(scheme, &address[..host]),
        &address[host..]
    )
}

/// `remote` as two spellings of the same one agree on it: over https, ssh or `git@host:path`.
fn plain(remote: &str) -> String {
    let remote = without_sign_in(remote);
    let short = |path: &str| {
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        path.trim_end_matches('/').to_string()
    };
    let path = remote.strip_prefix("file://").unwrap_or(&remote);
    if is_local(path) {
        let real = Path::new(path).canonicalize();
        return short(&real.map_or(path.to_string(), |real| real.display().to_string()));
    }
    let (host, path) = match remote.split_once("://") {
        Some((_, address)) => address.split_once('/').unwrap_or((address, "")),
        None => remote.split_once(':').unwrap_or((&remote, "")),
    };
    let host = host.rsplit('@').next().unwrap_or(host).to_lowercase();
    let host = [":443", ":80", ":22"]
        .iter()
        .find_map(|port| host.strip_suffix(port))
        .unwrap_or(&host);
    let path = short(path.trim_start_matches('/'));
    // GitHub also answers ssh at `ssh.github.com`, and reads a path in either case.
    match host {
        "github.com" | "ssh.github.com" => format!("github.com/{}", path.to_lowercase()),
        _ => format!("{host}/{path}"),
    }
}

/// The remote the folder at `bundle` was cloned from.
fn origin_of(bundle: &Path) -> Option<String> {
    let config = bundle.join(".git/config").display().to_string();
    let ask = ["config", "--file", &config, "--get", "remote.origin.url"];
    let url = git(bundle.parent().unwrap_or(bundle), &ask, REMOTE_ANSWERS).ok()?;
    Some(url.trim().to_string())
}

/// Every agent folder on this computer, wherever a command looks for one, and whether commands
/// take it for an agent. They don't once somebody set it aside under another name.
fn all_here() -> Vec<(PathBuf, bool)> {
    let (agent_home, user_home) = (env_agent_home(), user_home_dir());
    let mut folders = agent_folders(None, user_home.as_deref());
    folders.extend(agent_folders(agent_home.as_deref(), None));
    let inside = folders.iter().filter_map(|folder| folder.read_dir().ok());
    let inside = inside.flatten().flatten().map(|entry| {
        let folder = entry.path();
        let named = folder.extension().is_some_and(|e| e == "ouro");
        (folder, named)
    });
    let home = agent_home.into_iter().map(|home| (home, true));
    let mut all: Vec<(PathBuf, bool)> = home.chain(inside).collect();
    all.retain(|(bundle, _)| bundle.join("agent.json").is_file());
    all.sort();
    all
}

/// Whether a computer that runs the agent left a note on the remote lately. Each is a commit of its
/// own, made as it was written. Read anew and by name: one can be replaced at any moment.
fn recent(bundle: &Path) -> Result<bool, String> {
    let all = format!("+{NOTES}*:{NOTES}*");
    let ask = ["fetch", "--quiet", "--prune", "origin", &all];
    git(bundle, &ask, REMOTE_ANSWERS)?;
    let ask = ["for-each-ref", "--format=%(committerdate:unix)", NOTES];
    let made = git(bundle, &ask, REMOTE_ANSWERS)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.map_or(0, |since| since.as_secs());
    Ok(made
        .lines()
        .filter_map(|at| at.trim().parse::<u64>().ok())
        .any(|at| now.saturating_sub(at) < STILL_RUNS))
}

fn syncs(agent: Option<&Value>) -> bool {
    agent.is_some_and(|agent| agent["sync"]["enabled"] == true)
}

/// The agent's name by its remote, as `ouro clone` reads it (`inferAgentNameFromRemote`).
fn name_in(remote: &str) -> &str {
    let last = remote.trim_end_matches(['/', '\\']);
    let last = last.rsplit(['/', ':', '\\']).next().unwrap_or_default();
    let last = last.strip_suffix(".git").unwrap_or(last);
    last.strip_suffix(".ouro").unwrap_or(last)
}

/// Where agents are kept. Never inside one, which `OURO_AGENT_HOME` can be.
fn agents_folder() -> Option<PathBuf> {
    let (agent_home, user_home) = (env_agent_home(), user_home_dir());
    let agent_home = agent_home.filter(|home| !home.join("agent.json").is_file());
    let folders = agent_folders(agent_home.as_deref(), user_home.as_deref());
    folders.last().map(|folder| absolute(folder))
}

fn agent_json(bundle: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(bundle.join("agent.json")).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// The agent to bring here, and from where.
struct Coming {
    /// What git is given.
    remote: String,
    /// `remote` without its secret.
    shown: String,
    name: String,
    /// Where the agent goes.
    bundle: PathBuf,
    /// This command, to run again.
    again: String,
    /// Whether somebody said that no other computer runs the agent any more.
    stopped_there: bool,
}

/// What the remote holds, from one look at it.
struct Remote {
    /// Whether an ouro-v2 has run this agent.
    v2: bool,
    /// The other computers that left notes there.
    others: usize,
}

/// Why an agent isn't taken for one ouro-v2 runs.
enum Doubt {
    /// Nothing on its remote says so.
    NoSign,
    /// Its `bundle-meta.json` on the remote doesn't, though ouro-v2 has run it.
    NoMark,
    /// That file is kept out of git, and no computer has left a note lately.
    Quiet,
    /// The folder that is here doesn't.
    Here,
}

/// How `bring` left the agent.
struct Here {
    /// Whether it was fetched now, or was here before.
    fetched: bool,
    /// Whether `sync` was turned on now, which a daemon that is running doesn't take up.
    changed: bool,
    /// [`Remote::others`]
    others: usize,
}

/// How the wait for the other computers' notes ended.
#[derive(PartialEq)]
enum Notes {
    Read,
    /// They are here, and this computer's key doesn't open them.
    Sealed,
    /// They hadn't come in time.
    Late,
    /// They may be here, and couldn't be listed, for this reason.
    Unread(String),
    /// No other computer left any.
    None,
}

pub(crate) fn run(p: &Parsed) -> Result<ExecResult, Usage> {
    let given = arg(p, "remote").unwrap_or_default();
    let wrong = |thing: String, problem: String, fix: &str| Usage {
        thing,
        problem,
        fix: format!("{fix}, as in `{TOOL_NAME} clone https://github.com/you/ada.ouro.git`"),
        valid: Vec::new(),
    };
    if given.is_empty() || given.starts_with('-') {
        return Err(wrong(
            "remote".into(),
            format!("`{given}` is not a git remote"),
            "give the agent's git remote",
        ));
    }
    let remote = if is_local(given) {
        absolute(Path::new(given)).display().to_string()
    } else {
        given.to_string()
    };
    let named = flag(p, "agent").map(str::trim);
    let name = named.unwrap_or_else(|| name_in(&remote));
    let name = name.strip_suffix(".ouro").unwrap_or(name).to_string();
    if let Err(AgentResolveError::InvalidName { name, reason }) =
        resolve_agent_bundle(&name, None, None)
    {
        return Err(wrong(
            format!("agent name `{name}`"),
            reason,
            "add `--agent <name>` to name the agent",
        ));
    }
    let Some(folder) = agents_folder() else {
        return Ok(crate::refused(Box::new(failure(
            "clone",
            "no_home",
            "this account has no home folder to keep an agent in".into(),
            "set HOME and run it again".into(),
        ))));
    };
    let shown = without_sign_in(&remote);
    let mut again = format!("{TOOL_NAME} clone {}", shell_word(&shown));
    if named.is_some() {
        again += &format!(" --agent {}", shell_word(&name));
    }
    let stopped_there = has(p, "stopped-there");
    if stopped_there {
        again += " --stopped-there";
    }
    let bundle = folder.join(format!("{name}.ouro"));
    let coming = Coming {
        remote,
        shown,
        name,
        bundle,
        again,
        stopped_there,
    };
    // What a refusal says to run next is about this agent, wherever the command was typed.
    let _ = p.bundle.set(coming.bundle.clone());
    match coming.bring() {
        Ok(here) => coming.start(&here),
        Err(why) => Ok(crate::refused(why)),
    }
}

impl Coming {
    /// Puts the agent on this computer with its vault open and `sync` on.
    fn bring(&self) -> Result<Here, Refused> {
        let folder = self.bundle.parent().unwrap_or(&self.bundle);
        if let Err(e) = std::fs::create_dir_all(folder) {
            return refuse(
                "folder_unwritable",
                format!("could not make {}: {e}", folder.display()),
                format!("make that folder writable, then {}", self.once_more()),
            );
        }
        if let Err(why) = git(folder, &["--version"], REMOTE_ANSWERS) {
            return refuse(
                "git_missing",
                format!("git doesn't run on this computer ({why})"),
                format!(
                    "install git (on Linux, `{TOOL_NAME} git install` brings one), then {}",
                    self.once_more()
                ),
            );
        }
        let here = self.bundle.symlink_metadata().is_ok();
        let came = here.then(|| origin_of(&self.bundle)).flatten();
        let came = came.filter(|url| plain(url) == plain(&self.remote));
        if came.is_none() {
            self.not_already_here()?;
        }
        if here && came.is_none() {
            return refuse(
                "folder_taken",
                format!(
                    "{} is already there and didn't come from {}, so it was left as it is",
                    self.bundle.display(),
                    self.shown
                ),
                self.with_sign_in(format!(
                    "run `{TOOL_NAME} clone {} --agent <another name>`",
                    shell_word(&self.shown)
                )),
            );
        }
        let remote = self.look(folder, came.as_deref())?;
        if !here {
            self.fetch(folder, &remote)?;
            // It can have gone back to v1 while it came, which can take half an hour.
            if !self.stopped_there {
                self.still_v2_there(None)?;
            }
        } else {
            let here = ouro_update::runs_on_v2(&self.bundle, agent_json(&self.bundle).as_ref());
            let unsaid = remote.v2 && !self.bundle.join("bundle-meta.json").exists();
            if !here && !(unsaid && self.heard_lately(&self.bundle, came.as_deref())?) {
                return self.runs_on_v1(&Doubt::Here);
            }
            self.its_vault_opens_there(&self.bundle)?;
            if !self.stopped_there {
                let agent = self.still_v2_there(came.as_deref())?;
                if !syncs(agent_json(&self.bundle).as_ref()) {
                    self.hears_of_this_one(agent.as_ref())?;
                }
            }
            if let Err(problem) = self.mark(&self.bundle) {
                let fix = format!("correct that file, then {}", self.once_more());
                return refuse("folder_unwritable", problem, fix);
            }
        }
        self.open_vault()?;
        self.has_the_key(&remote)?;
        // Last, so that a run that stopped at the vault still finds it to do.
        let changed = self.turn_sync_on()?;
        Ok(Here {
            fetched: !here,
            changed,
            others: remote.others,
        })
    }

    /// Two copies on one computer would both answer, and share its one note on the remote.
    fn not_already_here(&self) -> Result<(), Refused> {
        let ours = plain(&self.remote);
        let same = |bundle: &PathBuf| {
            *bundle != self.bundle && origin_of(bundle).is_some_and(|url| plain(&url) == ours)
        };
        let (agents, aside): (Vec<_>, Vec<_>) =
            all_here().into_iter().partition(|(_, named)| *named);
        // Its daemon outlives the new name, and this computer's copies don't hear of each other.
        // It also saves to its old path, so a folder of that name can be back.
        let runs = |(folder, _): &(PathBuf, bool)| {
            same(folder) && !matches!(Reached::look(folder, SOON), Reached::Gone)
        };
        if let Some((folder, _)) = aside.into_iter().find(runs) {
            return refuse(
                "already_here",
                format!(
                    "the agent from {} still runs from {}, a folder somebody renamed, and a second copy here would answer everyone twice",
                    self.shown,
                    folder.display()
                ),
                format!(
                    "if a folder with its old name, which ends in `.ouro`, is there again, move that one somewhere else first (the running agent makes it). Give this folder its old name back, run `{TOOL_NAME} down --agent` with that name without `.ouro`, and rename it again; then {}",
                    self.once_more()
                ),
            );
        }
        let mut agents = agents.into_iter().map(|(bundle, _)| bundle);
        let Some(there) = agents.find(same) else {
            return Ok(());
        };
        let file = there.file_name().unwrap_or_default().to_string_lossy();
        let folder = there.parent();
        let ours = agent_folders(None, user_home_dir().as_deref());
        let first = if folder == self.bundle.parent() {
            String::new()
        } else if folder.is_some() && folder == ours.first().map(PathBuf::as_path) {
            "unset OURO_AGENT_HOME, then ".into()
        } else {
            let folder = folder.unwrap_or(&there).display().to_string();
            format!("set OURO_AGENT_HOME to {}, then ", shell_word(&folder))
        };
        let fix = match file.strip_suffix(".ouro") {
            // Not `up`, which would start one that an earlier `clone` stopped before it was safe.
            Some(name) => self.with_sign_in(format!(
                "to go on with that one, {first}run `{TOOL_NAME} clone {} --agent {}{}`",
                shell_word(&self.shown),
                shell_word(name),
                if self.stopped_there {
                    " --stopped-there"
                } else {
                    ""
                }
            )),
            None => format!(
                "to use that one, run `{TOOL_NAME} status --bundle {}`",
                shell_word(&there.display().to_string())
            ),
        };
        refuse(
            "already_here",
            format!(
                "this computer already has the agent from {}, in {}, and a second copy here would answer everyone twice",
                self.shown,
                there.display()
            ),
            fix,
        )
    }

    /// [`recent`], or why the remote couldn't be read.
    fn heard_lately(&self, bundle: &Path, saved: Option<&str>) -> Result<bool, Refused> {
        recent(bundle).or_else(|why| {
            let why = self.clean(&why, saved);
            refuse(
                "remote_unreachable",
                format!("could not read the notes in {}: {why}", self.shown),
                self.reach(&why, saved),
            )
        })
    }

    /// `agent.json` as the remote has it now, for an agent that is already here. It can have gone
    /// back to v1 on its other computer since it came, as while this one waited for its vault.
    fn still_v2_there(&self, saved: Option<&str>) -> Result<Option<Value>, Refused> {
        let ask = ["symbolic-ref", "--short", "HEAD"];
        let branch = git(&self.bundle, &ask, REMOTE_ANSWERS).unwrap_or_default();
        let branch = branch.trim();
        let switch = || {
            format!(
                "switch {} to the branch the agent syncs now, or push this one from there, then {}",
                self.bundle.display(),
                self.once_more()
            )
        };
        // git would take no branch for the remote's own, which can be another than the agent's.
        if branch.is_empty() {
            let problem = format!("{} is on no branch", self.bundle.display());
            return refuse("branch_missing", problem, switch());
        }
        let ask = ["fetch", "--quiet", "origin", branch];
        if let Err(why) = git(&self.bundle, &ask, FETCHED_WITHIN) {
            let why = self.clean(&why, saved);
            let fix = match why.contains("find remote ref") {
                true => switch(),
                false => self.reach(&why, saved),
            };
            return refuse(
                "remote_unreachable",
                format!("could not fetch `{branch}` from {}: {why}", self.shown),
                fix,
            );
        }
        let read = |file: &str| -> Option<Value> {
            let ask = ["show", &format!("FETCH_HEAD:{file}")];
            let text = git(&self.bundle, &ask, REMOTE_ANSWERS).ok()?;
            serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
        };
        let (agent, meta) = (read("agent.json"), read("bundle-meta.json"));
        if agent
            .as_ref()
            .is_some_and(|agent| agent["providerFallback"].is_object())
        {
            return Ok(agent);
        }
        match meta {
            Some(meta) if meta["engine"] == "rust-v2" => Ok(agent),
            // Going on adds no copy to one that runs here already.
            _ if !matches!(Reached::look(&self.bundle, SOON), Reached::Gone) => Ok(agent),
            Some(_) => self.runs_on_v1(&Doubt::NoMark),
            None if self.heard_lately(&self.bundle, saved)? => Ok(agent),
            None => self.runs_on_v1(&Doubt::Quiet),
        }
    }

    /// A computer whose `sync` is off never reads the remote, so it can't learn that the agent
    /// now runs here too, and both would answer.
    fn hears_of_this_one(&self, pushed: Option<&Value>) -> Result<(), Refused> {
        if self.stopped_there || syncs(pushed) {
            return Ok(());
        }
        // Not `self.name`: a first backup's remote is named after no agent.
        let job = label_for("NAME");
        refuse(
            "sync_off_there",
            format!(
                "`{}` has its `sync` off in {}, so a computer that still runs it wouldn't know it runs here too, and both would answer the same people",
                self.name, self.shown
            ),
            format!(
                "on the computer that runs it, set `sync.enabled` to true in its agent.json and restart it, and a few minutes later {}. If its folder there has no git remote called `origin`, as when only its first backup was made, its sync can't reach {}, so stop it there for good, with the agent's name there (its folder's name without `.ouro`) for NAME: run `{TOOL_NAME} down --agent NAME` and then, or it starts again at the next login, on a Mac `rm -f ~/Library/LaunchAgents/\"{job}.plist\" ~/Library/LaunchAgents/\"{job}.minder.plist\"`, or on Linux `systemctl --user disable ouro-v2-daemon-NAME.service` and `systemctl --user disable ouro-v2-minder-NAME.timer` (it's fine if that one isn't there). It then goes on here from what {} holds. Once no other computer runs it, {}",
                self.once_more(),
                self.shown,
                self.shown,
                self.vouched()
            ),
        )
    }

    /// Without a vault, the key to the other computers' notes comes only by hand. With a key of
    /// its own this computer couldn't read them, nor they its, and both would answer.
    fn has_the_key(&self, remote: &Remote) -> Result<(), Refused> {
        let state = self.bundle.join("state");
        let key = state.join("copies.key");
        if self.stopped_there
            || remote.others == 0
            || key.exists()
            || AgentVault::of(&self.bundle).is_some()
        {
            return Ok(());
        }
        // So that the key can be copied to where the fix says.
        let _ = std::fs::create_dir_all(&state);
        refuse(
            "key_missing",
            format!(
                "`{}` is in {}, but without a vault it can't get the key its computers share, and without that key both would answer the same people",
                self.name,
                self.bundle.display()
            ),
            format!(
                "copy `state/copies.key` from the agent's folder on its other computer to {}, then {}. If no other computer runs it any more, {}",
                key.display(),
                self.once_more(),
                self.vouched()
            ),
        )
    }

    /// How to run this command again, saying that no other computer runs the agent.
    fn vouched(&self) -> String {
        let run = format!("run `{} --stopped-there`", self.again);
        if self.bundle.exists() {
            return run;
        }
        self.with_sign_in(run)
    }

    /// A vault opens only for an agent in this account's own `AgentBundles`.
    fn its_vault_opens_there(&self, bundle: &Path) -> Result<(), Refused> {
        let agent = agent_json(bundle).unwrap_or_default();
        if agent["vault"]["email"].as_str().is_none() {
            return Ok(());
        }
        let ours = std::env::home_dir().map(|home| home.join("AgentBundles"));
        let real = |folder: &Path| folder.canonicalize().ok();
        let into = self.bundle.parent().and_then(real);
        if into.is_some() && into == ours.as_deref().and_then(real) {
            return Ok(());
        }
        let first = match self.bundle.exists() {
            true => format!("move {} to `~/AgentBundles`, then ", self.bundle.display()),
            false => String::new(),
        };
        refuse(
            "vault_unusable",
            format!(
                "`{}` has a vault, which opens only for an agent in `~/AgentBundles`, and OURO_AGENT_HOME puts it in {}",
                self.name,
                self.bundle.parent().unwrap_or(&self.bundle).display()
            ),
            format!("{first}unset OURO_AGENT_HOME and {}", self.once_more()),
        )
    }

    /// How to run this command again.
    fn once_more(&self) -> String {
        let run = format!("run `{}` again", self.again);
        // Once the agent is here, its own `origin` signs in.
        if self.bundle.exists() {
            return run;
        }
        self.with_sign_in(run)
    }

    /// `run`, which names the remote, and what is left out of it.
    fn with_sign_in(&self, run: String) -> String {
        if self.shown == self.remote {
            return run;
        }
        run + " (with the sign-in put back in the address; it is left out here)"
    }

    /// Whether the running daemon looks for the other computers' notes. `None` from a build
    /// before `/v1/health` said.
    fn meets_copies(&self) -> Option<bool> {
        let client = ControlClient::from_descriptor(&read_descriptor(&self.bundle)?);
        client.get("/v1/health").ok()?.1["meets_copies"].as_bool()
    }

    /// Without the mark, v1 on this computer would take the agent for its own until ouro-v2 has
    /// run it.
    fn mark(&self, bundle: &Path) -> Result<(), String> {
        if ouro_update::runs_on_v2(bundle, agent_json(bundle).as_ref()) {
            return Ok(());
        }
        ouro_arc::mark_engine_v2(bundle)
            .map_err(|e| format!("could not mark `{}` as ouro-v2's: {e}", self.name))
    }

    /// What git said, without a password or token of the remote given or the one saved here.
    fn clean(&self, said: &str, saved: Option<&str>) -> String {
        let mut said = said.to_string();
        for address in std::iter::once(self.remote.as_str()).chain(saved) {
            let address = address.trim_end_matches('/');
            if !address.is_empty() {
                said = said.replace(address, &without_sign_in(address));
            }
        }
        without_secret(&said)
    }

    /// Reads the remote. `saved` is the address an agent that is already here was cloned from.
    fn look(&self, folder: &Path, saved: Option<&str>) -> Result<Remote, Refused> {
        let ask = |dir: &Path, remote: &str| git(dir, &["ls-remote", "--", remote], REMOTE_ANSWERS);
        let said = match saved {
            None => ask(folder, &self.remote),
            Some(saved) if saved == self.remote => ask(&self.bundle, "origin"),
            // A sign-in in the address is newer than the one that was saved. Without one, the
            // saved address is likelier to sign in.
            Some(_) => {
                let first = match self.shown == self.remote {
                    true => ask(&self.bundle, "origin"),
                    false => Err(String::new()),
                };
                first.or_else(|why| {
                    let said = ask(&self.bundle, &self.remote);
                    let said = said.map_err(|e| if why.is_empty() { e } else { why })?;
                    let set = ["remote", "set-url", "origin", &self.remote];
                    git(&self.bundle, &set, REMOTE_ANSWERS)?;
                    Ok(said)
                })
            }
        };
        let said = match said {
            Ok(said) => said,
            Err(why) => {
                let why = self.clean(&why, saved);
                return refuse(
                    "remote_unreachable",
                    format!("could not read {}: {why}", self.shown),
                    self.reach(&why, saved),
                );
            }
        };
        let machine = ouro_core::turn::local_machine_id().unwrap_or_default();
        let notes = said.lines().filter_map(|line| line.split_once(NOTES));
        let notes: Vec<&str> = notes.map(|(_, machine)| machine.trim()).collect();
        Ok(Remote {
            v2: !notes.is_empty(),
            others: notes.iter().filter(|m| **m != machine).count(),
        })
    }

    /// What to do about a remote git couldn't read.
    fn reach(&self, why: &str, saved: Option<&str>) -> String {
        let says = |words: &[&str]| words.iter().any(|word| why.contains(word));
        let sign_in = [
            "Authentication failed",
            "could not read Username",
            "could not read Password",
            "terminal prompts disabled",
            "Repository not found",
            "returned error: 401",
            "returned error: 403",
        ];
        let first = if says(&["Host key verification failed"]) {
            "connect to that host once with `ssh` and accept its key"
        } else if says(&["Permission denied (publickey"]) {
            "add this computer's SSH key to an account that can read it"
        } else if says(&sign_in) && self.shown != self.remote {
            return format!(
                "the sign-in in the address was refused: run `{}` with one that works in the address",
                self.again
            );
        } else if says(&sign_in) && saved.is_some_and(|url| without_sign_in(url) != url) {
            return format!(
                "the sign-in saved in {} was refused: run `{}` with one that works in the address, as in `https://<user>:<token>@<host>/...`",
                self.bundle.join(".git/config").display(),
                self.again
            );
        } else if says(&sign_in) && self.remote.contains("github.com") {
            "sign git in with an account that can read it (`gh auth login`, then `gh auth setup-git`)"
        } else if says(&sign_in) {
            "sign git in to that host with an account that can read it"
        } else {
            "check the address and this computer's network"
        };
        format!("{first}, then {}", self.once_more())
    }

    /// Whether the agent just fetched into `bundle` runs on ouro-v2. It can keep `bundle-meta.json`
    /// out of git, so a recent note of a running ouro-v2 counts too. An old one doesn't, and none
    /// does when that file is there without ouro-v2's mark: they stay on the remote of an agent
    /// that went back to v1, whose computer would go on answering.
    fn came_from_v2(&self, bundle: &Path, remote: &Remote) -> Result<(), Refused> {
        if ouro_update::runs_on_v2(bundle, agent_json(bundle).as_ref()) {
            return Ok(());
        }
        if !remote.v2 {
            return self.runs_on_v1(&Doubt::NoSign);
        }
        // Somebody's word that no other computer runs it.
        if self.stopped_there {
            return Ok(());
        }
        if bundle.join("bundle-meta.json").exists() {
            return self.runs_on_v1(&Doubt::NoMark);
        }
        match self.heard_lately(bundle, None)? {
            true => Ok(()),
            false => self.runs_on_v1(&Doubt::Quiet),
        }
    }

    fn runs_on_v1<T>(&self, doubt: &Doubt) -> Result<T, Refused> {
        let (name, shown) = (&self.name, &self.shown);
        let here = self.bundle.exists();
        let aside = format!("move {} somewhere else, then ", self.bundle.display());
        let kept = if here { "" } else { ", so nothing was kept" };
        let at = shell_word(shown);
        // `ouro clone` takes no folder that is there. Without it, its saved sign-in is gone too.
        let v1 = self.with_sign_in(format!(
            "{}run `ouro clone {at} --agent {}`",
            if here { aside.as_str() } else { "" },
            shell_word(name)
        ));
        let again = self.once_more();
        let (says, sure) = match doubt {
            Doubt::NoSign => {
                return refuse(
                    "runs_on_v1",
                    format!("nothing in {shown} says `{name}` runs on ouro-v2{kept}"),
                    format!(
                        "for an agent on v1, {v1}; for one on ouro-v2, start it once on a computer that has it, with `sync` on, then {again}"
                    ),
                );
            }
            Doubt::Here => {
                return refuse(
                    "runs_on_v1",
                    format!(
                        "{} is already here, and nothing in it says ouro-v2 runs it",
                        self.bundle.display()
                    ),
                    format!(
                        "if v1 runs `{name}` on this computer, leave it there: `ouro up` starts it. If not, {aside}{}",
                        self.with_sign_in(format!("run `{}` again", self.again))
                    ),
                );
            }
            Doubt::NoMark => (
                "its bundle-meta.json there doesn't say it still does",
                format!(
                    "set `engine` to `rust-v2` in bundle-meta.json on a computer that runs it, and once that is in {shown},"
                ),
            ),
            Doubt::Quiet => (
                "no computer that runs it has left a note on its remote in the last half hour",
                "start it, with `sync` on, on a computer that has it, and a few minutes later"
                    .into(),
            ),
        };
        refuse(
            "runs_on_v1",
            format!(
                "ouro-v2 has run `{name}`, but {says}. If it went back to v1, both computers would answer the same people{kept}"
            ),
            format!(
                "if it runs on ouro-v2, {sure} {again}. If it went back to v1, take ouro-v2's notes off its remote: `git ls-remote {at} 'refs/ouro/copies/*'` lists them, and `git push {at} --delete <ref>`, run in any git folder, removes one. Then {v1}. Once no other computer runs it, {}",
                self.vouched()
            ),
        )
    }

    /// Clones beside where the agent goes and moves it there once it is known to be one, so a
    /// clone that fails or stops halfway is never taken for an agent.
    fn fetch(&self, folder: &Path, remote: &Remote) -> Result<(), Refused> {
        let coming = tempfile::Builder::new()
            .prefix(".clone-")
            .tempdir_in(folder);
        let coming = match coming {
            Ok(coming) => coming,
            Err(e) => {
                let problem = format!("could not write in {}: {e}", folder.display());
                let fix = format!("make that folder writable, then {}", self.once_more());
                return refuse("folder_unwritable", problem, fix);
            }
        };
        crate::printing::say_err!("{TOOL_NAME}: fetching `{}` from {}", self.name, self.shown);
        let ask = ["clone", "--quiet", "--", &self.remote, "agent"];
        if let Err(why) = git(coming.path(), &ask, FETCHED_WITHIN) {
            let why = self.clean(&why, None);
            let problem = format!("could not clone {}: {why}", self.shown);
            return refuse("clone_failed", problem, self.reach(&why, None));
        }
        let bundle = coming.path().join("agent");
        let Some(agent) = agent_json(&bundle) else {
            return refuse(
                "not_an_agent",
                format!(
                    "{} has no agent.json that can be read, so nothing was kept",
                    self.shown
                ),
                format!(
                    "give the remote of an agent's own bundle, as in `{TOOL_NAME} clone https://github.com/you/ada.ouro.git`"
                ),
            );
        };
        // Syncing another branch from here would push the wrong history to it.
        if let Some(branch) = agent["sync"]["branch"].as_str().filter(|b| !b.is_empty())
            && (branch.starts_with('-')
                || git(&bundle, &["switch", branch], FETCHED_WITHIN).is_err())
        {
            return refuse(
                "branch_missing",
                format!(
                    "`{}` syncs the branch `{branch}`, and {} has no such branch, so nothing was kept",
                    self.name, self.shown
                ),
                format!(
                    "on a computer that has `{}`, push that branch or correct `sync.branch` in agent.json, then {}",
                    self.name,
                    self.once_more()
                ),
            );
        }
        self.came_from_v2(&bundle, remote)?;
        self.its_vault_opens_there(&bundle)?;
        self.hears_of_this_one(Some(&agent))?;
        let put = self.mark(&bundle).and_then(|()| {
            std::fs::rename(&bundle, &self.bundle).map_err(|e| {
                let to = self.bundle.display();
                format!("could not put `{}` in {to}: {e}", self.name)
            })
        });
        match put {
            Ok(()) => Ok(()),
            Err(problem) => refuse("folder_unwritable", problem, self.once_more()),
        }
    }

    /// Whether it was off.
    fn turn_sync_on(&self) -> Result<bool, Refused> {
        let ask = ["symbolic-ref", "--short", "HEAD"];
        let branch = git(&self.bundle, &ask, REMOTE_ANSWERS).unwrap_or_default();
        // `main` is what sync takes when agent.json names none.
        let branch = Some(branch.trim()).filter(|b| !b.is_empty() && *b != "main");
        match ouro_daemon::agent_json::enable_sync(&self.bundle, branch) {
            Ok(changed) => Ok(changed),
            Err(why) => refuse(
                "agent_json_unwritable",
                format!(
                    "`{}` is in {}, but its sync can't be turned on: {why}",
                    self.name,
                    self.bundle.display()
                ),
                format!("correct agent.json there, then {}", self.once_more()),
            ),
        }
    }

    /// Reads the vault once: the daemon would start without it, and then none of what the vault
    /// signs in to works.
    fn open_vault(&self) -> Result<(), Refused> {
        let Some(vault) = AgentVault::of(&self.bundle) else {
            return Ok(());
        };
        let Err(e) = vault.within(VAULT_ANSWERS, |v| v.item("runtime/config").map(drop)) else {
            return Ok(());
        };
        let again = format!("then {}", self.once_more());
        let unlock = format!("`ouro vault unlock --agent {}`", shell_word(&self.name));
        let (code, why, fix, person) = match e.kind {
            VaultErrorKind::Locked => (
                "vault_locked",
                "its vault is locked on this computer".to_string(),
                format!("have the vault's owner run {unlock} here, {again}"),
                true,
            ),
            VaultErrorKind::WrongSecret => (
                "vault_locked",
                "its vault refused the unlock secret saved on this computer".into(),
                format!(
                    "have the vault's owner run {unlock} here with the current secret, {again}"
                ),
                true,
            ),
            VaultErrorKind::Passing => (
                "vault_unreachable",
                format!("its vault didn't answer: {e}"),
                format!("wait a minute, {again}"),
                false,
            ),
            VaultErrorKind::NotSetUp | VaultErrorKind::Unsupported | VaultErrorKind::Failed => (
                "vault_unusable",
                format!("its vault can't be used: {e}"),
                format!(
                    "see `ouro vault status --agent {}`, {again}",
                    shell_word(&self.name)
                ),
                false,
            ),
        };
        let problem = format!("`{}` is in {}, but {why}", self.name, self.bundle.display());
        let mut out = failure("clone", code, problem, fix);
        if let Some(error) = out.error.as_mut().filter(|_| person) {
            error.actor = Some("human-required".into());
        }
        Err(Box::new(out))
    }

    /// Runs another command on the agent.
    fn on_it(&self, words: &[&str]) -> Result<(Box<OutcomeBuilder>, String), Usage> {
        let bundle = self.bundle.display().to_string();
        let mut line: Vec<String> = words.iter().map(|w| w.to_string()).collect();
        let who = shortest_name(&self.bundle);
        match who.starts_with("--agent ") {
            true => line.extend(["--agent".into(), self.name.clone()]),
            false => line.extend(["--bundle".into(), bundle]),
        }
        let line = parse(&line).map_err(|(why, _)| why)?;
        match execute(&line, &mut std::io::empty(), None)? {
            ExecResult::Outcome { outcome, text } => Ok((outcome, text)),
            _ => Ok((Box::new(OutcomeBuilder::done("clone", "")), String::new())),
        }
    }

    fn start(&self, here: &Here) -> Result<ExecResult, Usage> {
        let who = shortest_name(&self.bundle);
        let moved = format!("{TOOL_NAME} doctor --moved {who}");
        let stopped = |mut out: Box<OutcomeBuilder>, what: &str| {
            out.action = "clone".into();
            if let Some(error) = out.error.as_mut() {
                error.problem = format!("`{}` {what}: {}", self.name, error.problem);
            }
            crate::refused(out)
        };
        let (up, _) = self.on_it(&["up"])?;
        if up.error.is_some() {
            let what = format!("is in {}, but didn't start", self.bundle.display());
            return Ok(stopped(up, &what));
        }
        // The daemon looks for the other computers' notes only when `sync` was on as it started.
        // It is asked, because an earlier run may have turned `sync` on and stopped before this.
        let running = up.data.is_some_and(|up| up["already_running"] == true);
        if running && !self.meets_copies().unwrap_or(!here.changed) {
            let before = read_descriptor(&self.bundle).map_or(0, |desc| desc.started_at_ms);
            let (again, _) = self.on_it(&["restart"])?;
            if again.error.is_some() {
                let what = "is here, but its daemon didn't restart to take up `sync`";
                return Ok(stopped(again, what));
            }
            // While it runs a turn, `restart` answers before the old daemon has stopped.
            let answers = || answering_since(&self.bundle) > before;
            if !wait(RESTARTED_WITHIN, Duration::from_millis(500), answers) {
                let late = failure(
                    "clone",
                    "daemon_not_answering",
                    format!(
                        "no new daemon has answered in {} seconds",
                        RESTARTED_WITHIN.as_secs()
                    ),
                    format!(
                        "read how the restart went in {}, then {}",
                        restart_log(&self.bundle).display(),
                        self.once_more()
                    ),
                );
                let what = "is here, but its daemon was told to restart to take up `sync`";
                return Ok(stopped(Box::new(late), what));
            }
        }
        let notes = self.settle(here.others > 0);
        let channels = self.channels();
        let (found, list) = self.on_it(&["doctor", "--moved"])?;
        if found.error.is_some() {
            let what = "is here and running, but what it can do here couldn't be checked";
            return Ok(stopped(found, what));
        }
        let data = found.data.unwrap_or_default();
        let headline = format!("`{}` is here and running.", self.name);
        let mut text = format!("{headline}\n{}{list}", channels.text);
        let mut next = found.next;
        match notes {
            Notes::Read | Notes::None => {}
            Notes::Late => {
                text += &format!(
                    "\nWhat its other computers could do hasn't arrived yet, so this list isn't compared with it: run `{moved}` in a few minutes.\n"
                );
                next = vec![next_step(
                    moved,
                    "compare again once the other computers' records are here",
                )];
            }
            Notes::Unread(ref why) => {
                text += &format!(
                    "\nWhat its other computers could do can't be read here ({why}), so this list isn't compared with it: do what the `copies` line of `{TOOL_NAME} doctor` says, then run `{moved}`.\n"
                );
                next = vec![next_step(moved, "compare once the notes can be read")];
            }
            Notes::Sealed if AgentVault::of(&self.bundle).is_some() => {
                let unlock = format!("ouro vault unlock --agent {}", shell_word(&self.name));
                text += &format!(
                    "\nWhat its other computers could do was written with another key than its vault's, so this list isn't compared with it: run `{unlock}` on each of them, then `{moved}` here 15 minutes later.\n"
                );
                next = vec![next_step(
                    moved,
                    "compare again once the other computers write with the vault's key",
                )];
            }
            Notes::Sealed => {
                let key = self.bundle.join("state/copies.key");
                let restart = format!("{TOOL_NAME} restart {who}");
                text += &format!(
                    "\nWhat its other computers could do can't be read with this computer's key, so this list isn't compared with it: copy `state/copies.key` from the agent's folder on one of them to {}, then run `{restart}` and `{moved}`.\n",
                    key.display()
                );
                next = vec![next_step(
                    restart,
                    "take up the copies key, once it is copied here from another of its computers",
                )];
            }
        }
        next.extend(channels.next);
        let mut summary = format!("{headline} {}", found.summary);
        if !channels.waiting.is_empty() {
            summary += &format!(" Not answering here yet: {}.", channels.waiting.join(", "));
        }
        if let Some(warning) = &channels.warning {
            summary += &format!(" {warning}");
        }
        let mut out = OutcomeBuilder::done("clone", summary);
        let mut abilities = data["abilities"].as_array().into_iter().flatten();
        out.findings = channels.findings || abilities.any(|a| a["state"] == "not_here");
        out.target = Some(AxRef {
            kind: "bundle".into(),
            id: self.name.clone(),
            name: None,
        });
        out.postcondition = Postcondition {
            checked: true,
            holds: Some(true),
            how: "the daemon answers here; `moved` is what `doctor --moved` found".into(),
        };
        out.data = Some(json!({
            "agent": self.name,
            "path": self.bundle,
            "fetched": here.fetched,
            "compared": notes == Notes::Read,
            "channels": channels.data,
            "channels_problem": channels.problem,
            "channels_warning": channels.warning,
            "moved": data,
        }));
        out.next = next;
        Ok(reply(out, text))
    }

    /// Sets up the agent's channels, such as Telegram, from what its vault keeps of them. One that
    /// can't come along is no reason to stop.
    fn channels(&self) -> Channels {
        if !cfg!(target_os = "macos") || AgentVault::of(&self.bundle).is_none() {
            return Channels::default();
        }
        let mut command = format!("{TOOL_NAME} senses --bring {}", shortest_name(&self.bundle));
        if self.stopped_there {
            command += " --stopped-there";
        }
        let daemon = match Daemon::open(&self.bundle) {
            Ok(daemon) => daemon,
            Err(e) => {
                let again = format!("run `{command}`");
                let out = failure("senses", "sense_connect_failed", e.to_string(), again);
                return Channels::of(out, "", command);
            }
        };
        let bring = || match sense_connect::bring(&daemon, self.stopped_there) {
            ExecResult::Outcome { outcome, text } => (*outcome, text),
            _ => (OutcomeBuilder::done("senses", ""), String::new()),
        };
        let old = answering_since(&self.bundle);
        let (mut brought, mut lines) = bring();
        // It was running a turn, so its restart is still to come.
        let came_back = || answering_since(&self.bundle) > old;
        if brought.state == OutcomeState::Queued
            && wait(RESTARTED_WITHIN, Duration::from_millis(500), came_back)
        {
            (brought, lines) = bring();
        }
        Channels::of(brought, &lines, command)
    }

    /// Waits for what the first list needs: the other computers' notes, when they left any, and
    /// Node, which the daemon downloads for the tool servers.
    fn settle(&self, others: bool) -> Notes {
        use ouro_core::tools::{Tools, Waiting};
        let until = Instant::now() + SETTLED_WITHIN;
        let tools = Tools::of_this_computer();
        let mut told = false;
        loop {
            let now = ouro_core::Clock::now_ms(&ouro_core::SystemClock);
            let said = copies::had_elsewhere(&self.bundle, now);
            // With a key here, notes that still can't be read never will be.
            let keyed = self.bundle.join("state/copies.key").exists();
            let notes = if !said.machines.is_empty() {
                Notes::Read
            } else if keyed && said.unreadable > 0 {
                Notes::Sealed
            } else if others {
                said.unread.map_or(Notes::Late, Notes::Unread)
            } else {
                Notes::None
            };
            let node = matches!(
                tools.waiting("node"),
                Some(Waiting::Coming(_) | Waiting::NotStarted)
            );
            // One failed look may be followed by one that works.
            let settled = !matches!(notes, Notes::Late | Notes::Unread(_));
            if (settled && !node) || Instant::now() >= until {
                return notes;
            }
            if !told {
                crate::printing::say_err!(
                    "{TOOL_NAME}: `{}` is running; comparing with its other computers",
                    self.name
                );
                told = true;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// What became of the agent's channels: nothing to say when it has none.
#[derive(Default)]
struct Channels {
    text: String,
    /// What became of each.
    data: Vec<Value>,
    /// Why none could be set up.
    problem: Option<Value>,
    /// What has to be done on the computer they came from.
    warning: Option<String>,
    /// Those that don't answer here.
    waiting: Vec<String>,
    findings: bool,
    next: Vec<NextStep>,
}

impl Channels {
    /// `command` is what brings them later.
    fn of(brought: OutcomeBuilder, lines: &str, command: String) -> Self {
        if let Some(error) = brought.error {
            let fix = error.fix.unwrap_or_default();
            return Self {
                text: format!(
                    "Its channels couldn't be set up: {}. Fix: {fix}\n",
                    error.problem.trim_end_matches('.')
                ),
                problem: Some(json!({"problem": error.problem, "fix": fix})),
                findings: true,
                next: vec![next_step(
                    command,
                    "set up its channels, once that is fixed",
                )],
                ..Self::default()
            };
        }
        let mut told = brought.data.unwrap_or_default();
        let warning = told["warning"].as_str().map(String::from);
        let Some(Value::Array(data)) =
            Some(told["channels"].take()).filter(|data| data != &json!([]))
        else {
            return Self::default();
        };
        let waiting = data.iter().filter(|c| c["state"] != "here");
        let waiting = waiting.filter_map(|c| c["sense"].as_str().map(String::from));
        let lines = lines.trim_end().lines().map(|line| format!("  {line}\n"));
        Self {
            text: format!("Its channels:\n{}", lines.collect::<String>()),
            waiting: waiting.collect(),
            problem: None,
            warning,
            data,
            findings: brought.findings,
            next: brought.next,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_names_its_agent() {
        for (remote, name) in [
            ("https://github.com/you/ada.ouro.git", "ada"),
            ("https://github.com/you/ada.ouro/", "ada"),
            ("git@example.com:ada.git", "ada"),
            ("/srv/agents/ada.ouro.git", "ada"),
        ] {
            assert_eq!(name_in(remote), name, "{remote}");
        }
    }

    #[test]
    fn what_became_of_its_channels_is_said_only_when_it_has_some() {
        let brought = |channels: Value| {
            let mut out = OutcomeBuilder::done("senses", "");
            out.data = Some(json!({"channels": channels}));
            out
        };
        let of = |brought, lines| Channels::of(brought, lines, "bring them".into());
        let none = of(brought(json!([])), "`ada` has no channels to bring.");
        assert!(none.text.is_empty() && none.data.is_empty() && none.problem.is_none());

        let mut some = brought(json!([{"sense": "imessage", "state": "needs_you"},
            {"sense": "mail", "state": "here"}]));
        some.findings = true;
        let some = of(some, "imessage: it needs BlueBubbles.\n");
        assert_eq!(
            some.text,
            "Its channels:\n  imessage: it needs BlueBubbles.\n"
        );
        assert!(some.findings);
        assert_eq!(some.waiting, ["imessage"]);

        let failed = failure("senses", "x", "its vault is shut.".into(), "open it".into());
        let failed = of(failed, "");
        assert!(failed.findings && failed.problem.is_some());
        assert_eq!(failed.next.len(), 1);
        assert_eq!(
            failed.text,
            "Its channels couldn't be set up: its vault is shut. Fix: open it\n"
        );
    }

    #[test]
    fn a_secret_in_a_remote_is_never_shown() {
        for (remote, shown) in [
            (
                "https://me:tok@example.com/a.git",
                "https://example.com/a.git",
            ),
            ("https://tok@example.com/a.git", "https://example.com/a.git"),
            (
                "ssh://git:pw@example.com/a.git",
                "ssh://git@example.com/a.git",
            ),
            ("https://example.com/a@b.git", "https://example.com/a@b.git"),
            ("git@example.com:a.git", "git@example.com:a.git"),
            (
                "fatal: no 'https://tok@example.com': see https://me:tok@example.com/b",
                "fatal: no 'https://example.com': see https://example.com/b",
            ),
        ] {
            assert_eq!(without_secret(remote), shown);
        }
        for quoted in ["p'w", "p`w", "p\"w", "p w"] {
            let shown = without_sign_in(&format!("https://me:{quoted}@example.com/a.git"));
            assert_eq!(shown, "https://example.com/a.git");
        }
    }

    #[test]
    fn two_spellings_of_a_remote_are_one() {
        let one = plain("https://me:tok@example.com/a.ouro.git");
        assert_eq!(one, plain("https://example.com/a.ouro/"));
        assert_ne!(one, plain("https://example.com/b.ouro.git"));
        for same in [
            "git@Example.com:a.ouro.git",
            "ssh://git@example.com:22/a.ouro",
            "https://example.com:443/a.ouro.git/",
        ] {
            assert_eq!(one, plain(same), "{same}");
        }
        assert_ne!(one, plain("ssh://git@example.com:2222/a.ouro"));
        assert_ne!(one, plain("https://example.com/A.ouro"));
        let hub = plain("https://github.com/You/Ada.ouro.git");
        assert_eq!(hub, plain("git@github.com:you/ada.ouro.git"));
        assert_eq!(hub, plain("ssh://git@ssh.github.com:443/you/ada.ouro.git"));
        assert_eq!(plain("file:///srv/ada.git"), plain("/srv/ada/"));
        assert!(is_local("../ada.git") && !is_local("example.com:ada.git"));
    }
}
