//! `ouro-v2 clone <remote>`: brings an agent to this computer from its git remote, starts it, and
//! lists what it could do on its other computers and can't here.
//!
//! It is one command to run again: a stop on the way, such as a locked vault, leaves the bundle
//! here, and the same command goes on from there. A folder that was there before is never changed
//! unless it came from the same remote, and a clone that turns out not to be an ouro-v2 agent
//! leaves nothing behind.

use crate::ax::{AxRef, OutcomeBuilder, Postcondition, TOOL_NAME, next_step};
use crate::backup_cli::reply;
use crate::memory_cli::shell_word;
use crate::{
    AgentResolveError, ExecResult, Parsed, Usage, absolute, agent_folders, arg, env_agent_home,
    execute, failure, flag, ouro_update, parse, resolve_agent_bundle, shortest_name, user_home_dir,
};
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

/// `remote` without the password or token in it, to print and to compare.
fn without_secret(remote: &str) -> String {
    let Some((scheme, rest)) = remote.split_once("://") else {
        return remote.into();
    };
    let host = rest.find('/').unwrap_or(rest.len());
    let Some(at) = rest[..host].rfind('@') else {
        return remote.into();
    };
    let user = rest[..at].split(':').next().unwrap_or_default();
    // A token can stand where the user does on the web; over ssh the user is part of the address.
    if scheme.starts_with("http") || user.is_empty() {
        format!("{scheme}://{}", &rest[at + 1..])
    } else {
        format!("{scheme}://{user}{}", &rest[at..])
    }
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
        Ok((fetched, remote)) => coming.start(fetched, remote),
        Err(why) => Ok(crate::refused(why)),
    }
}

impl Coming {
    /// Puts the agent on this computer with `sync` on and its vault open. Whether it was fetched
    /// now, and what its remote holds.
    fn bring(&self) -> Result<(bool, Remote), Refused> {
        let folder = self.bundle.parent().unwrap_or(&self.bundle);
        if let Err(e) = std::fs::create_dir_all(folder) {
            return refuse(
                "folder_unwritable",
                format!("could not make {}: {e}", folder.display()),
                format!("make that folder writable, then run `{}` again", self.again),
            );
        }
        if let Err(why) = git(folder, &["--version"], REMOTE_ANSWERS) {
            return refuse(
                "git_missing",
                format!("git doesn't run on this computer ({why})"),
                format!(
                    "install git (on Linux, `ouro git install` brings one), then run `{}` again",
                    self.again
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
                format!(
                    "run `{TOOL_NAME} clone {} --agent <another name>`",
                    shell_word(&self.shown)
                ),
            );
        }
        let remote = self.look(folder, here)?;
        if !here {
            self.fetch(folder, &remote)?;
        } else if !self.is_v2(&self.bundle, &remote) {
            return self.runs_on_v1(false);
        }
        self.turn_sync_on()?;
        self.open_vault()?;
        Ok((!here, remote))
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
                let why = why.replace(&self.remote, &self.shown);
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
        format!("{first}, then run `{}` again", self.again)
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
                "for an agent on v1, run `ouro clone {}`; for one on ouro-v2, start it once on a computer that has it, with `sync` on, then run `{}` again",
                shell_word(&self.shown),
                self.again
            ),
        )
    }

    /// Clones beside where the agent goes and moves it there once it is known to be one, so a
    /// clone that fails or stops halfway is never taken for an agent.
    fn fetch(&self, folder: &Path, remote: &Remote) -> Result<(), Refused> {
        let again = || format!("run `{}` again", self.again);
        let coming = tempfile::Builder::new()
            .prefix(".clone-")
            .tempdir_in(folder);
        let coming = match coming {
            Ok(coming) => coming,
            Err(e) => {
                let problem = format!("could not write in {}: {e}", folder.display());
                let fix = format!("make that folder writable, then {}", again());
                return refuse("folder_unwritable", problem, fix);
            }
        };
        eprintln!("{TOOL_NAME}: fetching `{}` from {}", self.name, self.shown);
        let ask = ["clone", "--quiet", "--", &self.remote, "agent"];
        if let Err(why) = git(coming.path(), &ask, FETCHED_WITHIN) {
            let why = why.replace(&self.remote, &self.shown);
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
                    again()
                ),
            );
        }
        if !self.is_v2(&bundle, remote) {
            return self.runs_on_v1(true);
        }
        // Without it, v1 on this computer would take the agent for its own until ouro-v2 runs it.
        let meta = bundle.join("bundle-meta.json");
        let marked = match meta.exists() {
            true => Ok(()),
            false => std::fs::write(&meta, "{\n  \"engine\": \"rust-v2\"\n}\n"),
        };
        if let Err(e) = marked.and_then(|()| std::fs::rename(&bundle, &self.bundle)) {
            let problem = format!(
                "could not put `{}` in {}: {e}",
                self.name,
                self.bundle.display()
            );
            return refuse("folder_unwritable", problem, again());
        }
        Ok(())
    }

    fn turn_sync_on(&self) -> Result<(), Refused> {
        let ask = ["symbolic-ref", "--short", "HEAD"];
        let branch = git(&self.bundle, &ask, REMOTE_ANSWERS).unwrap_or_default();
        // `main` is what sync takes when agent.json names none.
        let branch = Some(branch.trim()).filter(|b| !b.is_empty() && *b != "main");
        match ouro_daemon::agent_json::enable_sync(&self.bundle, branch) {
            Ok(_) => Ok(()),
            Err(why) => refuse(
                "agent_json_unwritable",
                format!(
                    "`{}` is in {}, but its sync can't be turned on: {why}",
                    self.name,
                    self.bundle.display()
                ),
                format!("correct agent.json there, then run `{}` again", self.again),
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
        let again = format!("then run `{}` again", self.again);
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

    fn start(&self, fetched: bool, remote: Remote) -> Result<ExecResult, Usage> {
        let moved = format!("{TOOL_NAME} doctor --moved {}", shortest_name(&self.bundle));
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
        let heard = self.settle(remote.others > 0);
        let (found, list) = self.on_it(&["doctor", "--moved"])?;
        if found.error.is_some() {
            let what = "is here and running, but what it can do here couldn't be checked";
            return Ok(stopped(found, what));
        }
        let data = found.data.unwrap_or_default();
        let headline = format!("`{}` is here and running.", self.name);
        let mut text = format!("{headline}\n{list}");
        let mut next = found.next;
        if !heard {
            text += &format!(
                "\nWhat its other computers could do hasn't arrived yet, so this list isn't compared with it: run `{moved}` in a few minutes.\n"
            );
            next = vec![next_step(
                moved,
                "compare again once the other computers' records are here",
            )];
        }
        let mut out = OutcomeBuilder::done("clone", format!("{headline} {}", found.summary));
        let mut abilities = data["abilities"].as_array().into_iter().flatten();
        out.findings = abilities.any(|a| a["state"] == "not_here");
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
            "fetched": fetched,
            "compared": heard,
            "moved": data,
        }));
        out.next = next;
        Ok(reply(out, text))
    }

    /// Waits for what the first list needs: the other computers' notes, when they left any, and
    /// Node, which the daemon downloads for the tool servers. Whether the notes have come.
    fn settle(&self, others: bool) -> bool {
        use ouro_core::tools::{Tools, Waiting};
        let until = Instant::now() + SETTLED_WITHIN;
        let tools = Tools::of_this_computer();
        let mut told = false;
        loop {
            let now = ouro_core::Clock::now_ms(&ouro_core::SystemClock);
            let heard = !others || {
                let said = copies::had_elsewhere(&self.bundle, now);
                // With the vault's key here, notes that still can't be read never will be.
                let keyed = self.bundle.join("state/copies.key").exists();
                !said.machines.is_empty() || (keyed && said.unreadable > 0)
            };
            let node = matches!(
                tools.waiting("node"),
                Some(Waiting::Coming(_) | Waiting::NotStarted)
            );
            if (heard && !node) || Instant::now() >= until {
                return heard;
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
        ] {
            assert_eq!(without_secret(remote), shown);
        }
    }

    #[test]
    fn two_spellings_of_a_remote_are_one() {
        let one = plain("https://me:tok@example.com/a.ouro.git");
        assert_eq!(one, plain("https://example.com/a.ouro/"));
        assert_ne!(one, plain("https://example.com/b.ouro.git"));
        assert!(is_local("../ada.git") && !is_local("example.com:ada.git"));
    }
}
