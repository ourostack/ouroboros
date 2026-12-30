//! A first, private copy of the files hatch created. This never configures periodic sync,
//! publishes a bundle's existing git history, or picks a destination for an older bundle.

use base64::{Engine, engine::general_purpose::STANDARD};
use ouro_daemon::heart::git::{git_in, run_until};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

#[derive(Serialize)]
pub(crate) struct Report {
    pub message: String,
    confirmed: bool,
    previously_verified: bool,
    repository: Option<String>,
    revision: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Account {
    login: String,
    id: u64,
}

#[derive(Serialize, Deserialize)]
struct Copy {
    name: String,
    attempt: String,
    files: BTreeMap<String, String>,
    owner: Option<Account>,
    repo_id: Option<u64>,
    revision: Option<String>,
    #[serde(default)]
    confirmed: bool,
}

struct Attempt<'a> {
    root: &'a Path,
    record: PathBuf,
    until: Instant,
}

impl Attempt<'_> {
    fn save(&self, copy: &Copy) -> Result<(), String> {
        let mut file = tempfile::NamedTempFile::new_in(self.root.join("state")).map_err(io)?;
        serde_json::to_writer(&mut file, copy).map_err(|e| e.to_string())?;
        file.persist(&self.record).map_err(|e| io(e.error))?;
        Ok(())
    }

    fn run(&self, mut cmd: Command) -> Result<String, String> {
        // Use gh's signed-in account, never a token inherited from a build or agent turn.
        cmd.env("PATH", ouro_core::exec::tool_path())
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_ENTERPRISE_TOKEN")
            .env_remove("GITHUB_ENTERPRISE_TOKEN")
            .env("GH_PROMPT_DISABLED", "1");
        let left = self
            .until
            .checked_duration_since(Instant::now())
            .ok_or("the backup timed out")?;
        run_until(cmd, None, left, &AtomicBool::new(false)).map(|out| out.trim().to_owned())
    }

    fn github(&self, args: &[&str]) -> Result<Value, String> {
        let mut gh = Command::new("gh");
        gh.args(["api", "--hostname", "github.com"]).args(args);
        let text = self
            .run(gh)
            .map_err(|_| "couldn't reach GitHub with `gh`")?;
        serde_json::from_str(&text).map_err(|_| "couldn't read GitHub's reply".into())
    }

    fn private(&self, copy: &Copy, full: &str) -> Result<u64, String> {
        let repo = self.github(&[&format!("repos/{full}")])?;
        if repo["visibility"] != "private" || repo["private"] != true {
            return Err(format!(
                "{full} is not private; check its visibility on GitHub"
            ));
        }
        let id = repo["id"]
            .as_u64()
            .ok_or("GitHub didn't identify the repository")?;
        if repo["full_name"] != full
            || repo["owner"]["id"].as_u64() != copy.owner.as_ref().map(|user| user.id)
            || copy.repo_id.is_some_and(|expected| expected != id)
            || repo["description"] != format!("Ouro backup {}", copy.attempt)
        {
            return Err(
                "GitHub returned a different repository; check the account and repository".into(),
            );
        }
        Ok(id)
    }

    fn backup(&self, copy: &mut Copy) -> Result<String, String> {
        if !copy.name.strip_prefix("ouro-").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        }) {
            return Err("invalid repository name in state/first-backup.json".into());
        }
        if copy.confirmed
            && let (Some(owner), Some(_)) = (&copy.owner, &copy.revision)
        {
            return Ok(format!("{}/{}", owner.login, copy.name));
        }
        ouro_arc::assert_state_ignored(self.root).map_err(|e| e.to_string())?;
        let user = self.github(&["user"]).map_err(|_| {
            "install Git and the GitHub CLI, check the connection and run `gh auth login --hostname github.com`"
        })?;
        let user: Account =
            serde_json::from_value(user).map_err(|_| "GitHub didn't identify the account")?;
        if user.login.is_empty()
            || !user
                .login
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("invalid GitHub account name".into());
        }
        let full = format!("{}/{}", user.login, copy.name);
        if let Some(owner) = &copy.owner {
            if (owner.id, &owner.login) != (user.id, &user.login) {
                return Err(format!(
                    "switch back with `gh auth switch --hostname github.com --user {}`",
                    owner.login
                ));
            }
        } else {
            copy.owner = Some(user);
            self.save(copy)?;
        }
        if copy.repo_id.is_none() {
            // Creation may already have succeeded before the last `up` ended. The same
            // random name and account let the read below reconcile a lost reply.
            let created = self.github(&[
                "user/repos",
                "-f",
                &format!("name={}", copy.name),
                "-F",
                "private=true",
                "-f",
                &format!("description=Ouro backup {}", copy.attempt),
            ]);
            if let Ok(repo) = &created {
                copy.repo_id = Some(
                    repo["id"]
                        .as_u64()
                        .ok_or("GitHub didn't identify the new repository")?,
                );
                self.save(copy)?;
            }
        }
        copy.repo_id = Some(self.private(copy, &full)?);
        self.save(copy)?;

        let scratch = tempfile::tempdir().map_err(io)?;
        let git = |args: &[&str]| {
            let mut cmd = git_in(scratch.path());
            // A separate index and object store, and no hooks, signing or URL rewrites
            // from this machine's repositories. Push only to the address we checked.
            cmd.env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_TEMPLATE_DIR")
            .args([
                "-c",
                "user.name=Ouro",
                "-c",
                "user.email=ouro@ouro.local",
                "-c",
                "credential.helper=!gh auth git-credential",
                "-c",
                "http.followRedirects=false",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args);
            self.run(cmd).map_err(
                |_| "Git couldn't copy the hatchling; check `git --version` and `gh auth status`",
            )
        };
        git(&["init", "-q", "--initial-branch=main"])?;
        let url = format!("https://github.com/{full}.git");
        let remote = || git(&["ls-remote", "--refs", &url]);
        if remote()?.is_empty() {
            if !copy.files.contains_key("agent.json") {
                return Err("the backup list has no agent.json".into());
            }
            for (file, contents) in &copy.files {
                if file != ".gitignore"
                    && file.split('/').any(|part| {
                        part.is_empty()
                            || part.starts_with('.')
                            || part.eq_ignore_ascii_case("state")
                            || part.contains(['\\', ':'])
                    })
                {
                    return Err("unexpected file in state/first-backup.json".into());
                }
                let path = scratch.path().join(file);
                if let Some(dir) = path.parent() {
                    fs::create_dir_all(dir).map_err(io)?;
                }
                let bytes = STANDARD
                    .decode(contents)
                    .map_err(|_| "unreadable file in the first backup")?;
                fs::write(path, bytes).map_err(io)?;
            }
            git(&["add", "--all", "--", "."])?;
            git(&["commit", "-qm", "Keep the new agent's files"])?;
            let revision = git(&["rev-parse", "HEAD"])?;
            copy.revision = Some(revision.clone());
            self.save(copy)?;
            self.private(copy, &full)?;
            git(&[
                "push",
                "--quiet",
                &url,
                &format!("{revision}:refs/heads/main"),
            ])?;
        }
        let revision = copy
            .revision
            .as_ref()
            .ok_or("the destination already has other files")?;
        if remote()? != format!("{revision}\trefs/heads/main") {
            return Err("GitHub didn't confirm the same revision; check the repository".into());
        }
        self.private(copy, &full)?;
        copy.confirmed = true;
        copy.files.clear();
        self.save(copy)?;
        Ok(full)
    }
}

fn io(e: std::io::Error) -> String {
    format!("couldn't read or save the first backup: {e}")
}

struct BackupLock(fs::File);

impl BackupLock {
    fn acquire(root: &Path) -> Result<Self, String> {
        let file = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("state/first-backup.lock"))
            .map_err(io)?;
        file.try_lock()
            .map_err(|_| "another up is checking the backup")?;
        Ok(Self(file))
    }
}

impl Drop for BackupLock {
    fn drop(&mut self) {
        // A fork can retain a copy of the description after this scope ends.
        let _ = self.0.unlock();
    }
}

pub(crate) fn for_up(root: &Path) -> Option<Report> {
    let record = root.join("state/first-backup.json");
    if matches!(record.try_exists(), Ok(false)) {
        return None;
    }
    // Half the wrapper's two-minute wait for `up`, leaving the rest for startup.
    // #3807, 2026-12-27: a starting estimate for one small hatchling.
    let attempt = Attempt {
        root,
        record,
        until: Instant::now() + Duration::from_secs(60),
    };
    let back_up = || -> Result<Report, String> {
        let _lock = BackupLock::acquire(root)?;
        let mut copy: Copy = serde_json::from_slice(&fs::read(&attempt.record).map_err(io)?)
            .map_err(|_| "can't read state/first-backup.json")?;
        let previous = copy.confirmed;
        let full = attempt.backup(&mut copy)?;
        let status = if previous {
            "Previously verified private backup"
        } else {
            "Private backup"
        };
        Ok(Report {
            message: format!(
                " {status} of the initial files: https://github.com/{full}. Later changes and local state stay here."
            ),
            confirmed: true,
            previously_verified: previous,
            repository: Some(full),
            revision: copy.revision,
        })
    };
    Some(back_up().unwrap_or_else(|why| Report {
        message: format!(
            " No confirmed backup: {why}. Retry `ouro-v2 up {}`.",
            crate::shortest_name(root)
        ),
        confirmed: false,
        previously_verified: false,
        repository: None,
        revision: None,
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn backup_lock_releases_with_a_copied_file_retained() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("state")).unwrap();
        let owner = BackupLock::acquire(dir.path()).unwrap();
        let copy = owner.0.try_clone().unwrap();
        assert!(BackupLock::acquire(dir.path()).is_err());
        let observer = fs::File::options()
            .write(true)
            .open(dir.path().join("state/first-backup.lock"))
            .unwrap();
        assert!(matches!(
            observer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        let independent = tempfile::tempdir().unwrap();
        fs::create_dir(independent.path().join("state")).unwrap();
        let other = BackupLock::acquire(independent.path()).unwrap();
        drop(other);
        drop(owner);
        observer.try_lock().unwrap();
        drop(copy);
        assert!(BackupLock::acquire(dir.path()).is_err());
        observer.unlock().unwrap();
        let successor = BackupLock::acquire(dir.path()).unwrap();
        assert!(matches!(
            observer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(successor);
        observer.try_lock().unwrap();
        observer.unlock().unwrap();
    }
}
