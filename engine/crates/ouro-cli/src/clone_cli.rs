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
use crate::restart_cli::{COMES_BACK, answering_since, wait};
use crate::{
    AgentResolveError, ExecResult, Parsed, Usage, absolute, agent_folders, arg, env_agent_home,
    execute, failure, flag, ouro_update, parse, resolve_agent_bundle, sense_connect, shortest_name,
    user_home_dir,
};
use ouro_daemon::Daemon;
use ouro_daemon::control_api::{ControlClient, read_descriptor};
use ouro_daemon::heart::copies;
use ouro_daemon::heart::git::{git_in, run_until};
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
        rest = address;
        let ends = |c: char| c == '/' || c.is_whitespace() || "'\"`".contains(c);
        let host = address.find(ends).unwrap_or(address.len());
        if let Some(at) = address[..host].rfind('@') {
            // A token can stand where the user does on the web; over ssh the user is part of the
            // address.
            let web = scheme.ends_with("http://") || scheme.ends_with("https://");
            let user = address[..at].split(':').next().unwrap_or_default();
            if !web && !user.is_empty() {
                out += user;
                out.push('@');
            }
            rest = &address[at + 1..];
        }
    }
    out + rest
}

/// `remote` as two spellings of the same one agree on it.
fn plain(remote: &str) -> String {
    let remote = without_secret(remote);
    if is_local(&remote)
        && let Ok(real) = Path::new(&remote).canonicalize()
    {
        return real.display().to_string();
    }
    let end = remote.trim_end_matches('/');
    end.strip_suffix(".git").unwrap_or(end).to_string()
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
}

/// What the remote holds, from one look at it.
struct Remote {
    /// Whether an ouro-v2 has run this agent.
    v2: bool,
    /// The other computers that left notes there.
    others: usize,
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
    let shown = without_secret(&remote);
    let mut again = format!("{TOOL_NAME} clone {}", shell_word(&shown));
    if named.is_some() {
        again += &format!(" --agent {}", shell_word(&name));
    }
    let bundle = folder.join(format!("{name}.ouro"));
    let coming = Coming {
        remote,
        shown,
        name,
        bundle,
        again,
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
                    "install git (on Linux, `ouro git install` brings one), then {}",
                    self.once_more()
                ),
            );
        }
        let here = self.bundle.symlink_metadata().is_ok();
        if here && !self.came_from_here() {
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
        let remote = self.look(folder, here)?;
        if !here {
            self.fetch(folder, &remote)?;
        } else if !self.is_v2(&self.bundle, &remote) {
            return self.runs_on_v1(false);
        } else if let Err(problem) = self.mark(&self.bundle) {
            let fix = format!("correct that file, then {}", self.once_more());
            return refuse("folder_unwritable", problem, fix);
        }
        self.open_vault()?;
        // Last, so that a run that stopped at the vault still finds it to do.
        let changed = self.turn_sync_on()?;
        Ok(Here {
            fetched: !here,
            changed,
            others: remote.others,
        })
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

    /// Whether the folder that is already there is a clone of the same remote.
    fn came_from_here(&self) -> bool {
        let config = self.bundle.join(".git/config").display().to_string();
        let ask = ["config", "--file", &config, "--get", "remote.origin.url"];
        let folder = self.bundle.parent().unwrap_or(&self.bundle);
        git(folder, &ask, REMOTE_ANSWERS).is_ok_and(|url| plain(url.trim()) == plain(&self.remote))
    }

    fn look(&self, folder: &Path, here: bool) -> Result<Remote, Refused> {
        // The one that is here knows its remote with whatever signs in to it.
        let (dir, remote) = match here {
            true => (self.bundle.as_path(), "origin"),
            false => (folder, self.remote.as_str()),
        };
        let said = match git(dir, &["ls-remote", "--", remote], REMOTE_ANSWERS) {
            Ok(said) => said,
            Err(why) => {
                let why = without_secret(&why);
                return refuse(
                    "remote_unreachable",
                    format!("could not read {}: {why}", self.shown),
                    self.reach(&why),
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
    fn reach(&self, why: &str) -> String {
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
        } else if says(&sign_in) && self.remote.contains("github.com") {
            "sign git in with an account that can read it (`gh auth login`, then `gh auth setup-git`)"
        } else if says(&sign_in) {
            "sign git in to that host with an account that can read it"
        } else {
            "check the address and this computer's network"
        };
        format!("{first}, then {}", self.once_more())
    }

    fn is_v2(&self, bundle: &Path, remote: &Remote) -> bool {
        // An agent can keep `bundle-meta.json` out of git, so what only ouro-v2 pushes counts too.
        remote.v2 || ouro_update::runs_on_v2(bundle, agent_json(bundle).as_ref())
    }

    fn runs_on_v1<T>(&self, fetched: bool) -> Result<T, Refused> {
        let kept = if fetched { ", so nothing was kept" } else { "" };
        refuse(
            "runs_on_v1",
            format!(
                "nothing in {} says `{}` runs on ouro-v2{kept}",
                self.shown, self.name
            ),
            format!(
                "for an agent on v1, run `ouro clone {}`; for one on ouro-v2, start it once on a computer that has it, with `sync` on, then {}",
                shell_word(&self.shown),
                self.once_more()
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
        eprintln!("{TOOL_NAME}: fetching `{}` from {}", self.name, self.shown);
        let ask = ["clone", "--quiet", "--", &self.remote, "agent"];
        if let Err(why) = git(coming.path(), &ask, FETCHED_WITHIN) {
            let why = without_secret(&why);
            let problem = format!("could not clone {}: {why}", self.shown);
            return refuse("clone_failed", problem, self.reach(&why));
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
        if !self.is_v2(&bundle, remote) {
            return self.runs_on_v1(true);
        }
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
        match execute(&parse(&line)?, &mut std::io::empty(), None)? {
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
            let (again, _) = self.on_it(&["restart"])?;
            if again.error.is_some() {
                let what = "is here, but its daemon didn't restart to take up `sync`";
                return Ok(stopped(again, what));
            }
        }
        let notes = self.settle(here.others > 0);
        let channels = self.channels()?;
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
        let mut told = json!({
            "agent": self.name,
            "path": self.bundle,
            "fetched": here.fetched,
            "compared": notes == Notes::Read,
            "channels": channels.data,
            "moved": data,
        });
        if let Some(problem) = channels.problem {
            told["channels_problem"] = problem;
        }
        out.data = Some(told);
        out.next = next;
        Ok(reply(out, text))
    }

    /// Sets up the agent's channels, such as Telegram, from what its vault keeps of them. One that
    /// can't come along is no reason to stop.
    fn channels(&self) -> Result<Channels, Usage> {
        if !cfg!(target_os = "macos") || AgentVault::of(&self.bundle).is_none() {
            return Ok(Channels::default());
        }
        let command = format!("{TOOL_NAME} senses --bring {}", shortest_name(&self.bundle));
        let daemon = match Daemon::open(&self.bundle) {
            Ok(daemon) => daemon,
            Err(e) => {
                let again = format!("run `{command}`");
                let out = failure("senses", "sense_connect_failed", e.to_string(), again);
                return Ok(Channels::of(out, "", command));
            }
        };
        let bring = || match sense_connect::bring(&daemon, None) {
            ExecResult::Outcome { outcome, text } => (*outcome, text),
            _ => (OutcomeBuilder::done("senses", ""), String::new()),
        };
        let old = answering_since(&self.bundle);
        let (mut brought, mut lines) = bring();
        // It was in the middle of something, so its restart is still to come.
        let came_back = || answering_since(&self.bundle) > old;
        if brought.state == OutcomeState::Queued
            && wait(COMES_BACK, Duration::from_millis(500), came_back)
        {
            let before = brought.data;
            (brought, lines) = bring();
            keep_warnings(before, &mut brought, &mut lines);
        }
        Ok(Channels::of(brought, &lines, command))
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
                Notes::Late
            } else {
                Notes::None
            };
            let node = matches!(
                tools.waiting("node"),
                Some(Waiting::Coming(_) | Waiting::NotStarted)
            );
            if (notes != Notes::Late && !node) || Instant::now() >= until {
                return notes;
            }
            if !told {
                eprintln!(
                    "{TOOL_NAME}: `{}` is running; comparing with its other computers",
                    self.name
                );
                told = true;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// A channel set up by the first try is simply there for the second, which no longer knows that
/// it came from another computer.
fn keep_warnings(mut before: Option<Value>, now: &mut OutcomeBuilder, lines: &mut String) {
    let of = |data: Option<&mut Value>| match data.map(|data| data["channels"].take()) {
        Some(Value::Array(channels)) => channels,
        _ => Vec::new(),
    };
    let before = of(before.as_mut());
    let mut channels = of(now.data.as_mut());
    for channel in &mut channels {
        let was = before.iter().find(|was| was["sense"] == channel["sense"]);
        let Some(warning) = was.and_then(|was| was["warning"].as_str()) else {
            continue;
        };
        if channel["state"] != "here" || !channel["warning"].is_null() {
            continue;
        }
        channel["warning"] = json!(warning);
        let sense = channel["sense"].as_str().unwrap_or_default();
        *lines = lines.trim_end().to_string();
        lines.push_str(&format!("\n{sense}: {warning}"));
    }
    if let Some(data) = now.data.as_mut() {
        data["channels"] = json!(channels);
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
        let data = brought.data.map(|mut data| data["channels"].take());
        let Some(Value::Array(data)) = data.filter(|data| data != &json!([])) else {
            return Self::default();
        };
        let waiting = data.iter().filter(|c| c["state"] != "here");
        let waiting = waiting.filter_map(|c| c["sense"].as_str().map(String::from));
        let lines = lines.trim_end().lines().map(|line| format!("  {line}\n"));
        Self {
            text: format!("Its channels:\n{}", lines.collect::<String>()),
            waiting: waiting.collect(),
            problem: None,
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

        let mut one = brought(json!([{"sense": "imessage", "state": "needs_you"},
            {"sense": "mail", "state": "here"}]));
        one.findings = true;
        let one = of(one, "imessage: it needs BlueBubbles.\n");
        assert_eq!(
            one.text,
            "Its channels:\n  imessage: it needs BlueBubbles.\n"
        );
        assert!(one.findings && one.data[0]["sense"] == "imessage");
        assert_eq!(one.waiting, ["imessage"]);

        let failed = failure("senses", "x", "its vault is shut.".into(), "open it".into());
        let failed = of(failed, "");
        assert!(failed.findings, "the clone still says so");
        assert!(failed.data.is_empty() && failed.problem.is_some());
        assert_eq!(failed.next.len(), 1);
        assert_eq!(
            failed.text,
            "Its channels couldn't be set up: its vault is shut. Fix: open it\n"
        );
    }

    #[test]
    fn a_channel_that_waited_for_the_restart_still_warns_of_its_old_computer() {
        let tried = |state: &str, warning: Value| {
            let mut out = OutcomeBuilder::done("senses", "");
            out.data = Some(json!({"channels": [
                {"sense": "mail", "state": state, "warning": warning},
                {"sense": "voice", "state": "elsewhere", "warning": null}]}));
            out
        };
        let first = tried("restarting", json!("Remove `ada` from old Mac."));
        let mut second = tried("here", Value::Null);
        let mut lines = "mail: it works here already.\nvoice: it stays.\n".to_string();
        keep_warnings(first.data, &mut second, &mut lines);
        assert_eq!(
            lines,
            "mail: it works here already.\nvoice: it stays.\nmail: Remove `ada` from old Mac."
        );
        let now = &second.data.unwrap()["channels"];
        assert_eq!(now[0]["warning"], "Remove `ada` from old Mac.");
        assert!(now[1]["warning"].is_null());
    }

    #[test]
    fn two_spellings_of_a_remote_are_one() {
        let one = plain("https://me:tok@example.com/a.ouro.git");
        assert_eq!(one, plain("https://example.com/a.ouro/"));
        assert_ne!(one, plain("https://example.com/b.ouro.git"));
        assert!(is_local("../ada.git") && !is_local("example.com:ada.git"));
    }
}
