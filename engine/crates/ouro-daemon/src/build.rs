//! The running image keeps its own identity after an atomic upgrade. Read the replacement's
//! stamp as data: never run a binary found on disk to learn its version.
use crate::ENGINE_NAME;
use crate::source;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

#[derive(Default, Deserialize, PartialEq)]
pub struct Build {
    version: String,
    pub commit: Option<String>,
    pub main: Option<String>,
    on_main: Option<bool>,
    pub dirty: Option<bool>,
    base: Option<String>,
    history: Vec<String>,
    missing: Vec<String>,
    inputs: Option<String>,
}

impl Build {
    pub fn current() -> Self {
        let stamp = concat!("\x1eouro-v2-build:", env!("OURO_ENGINE_BUILD"), "\x1e");
        Self::parse(stamp.as_bytes()).unwrap_or_default()
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let body = bytes
            .strip_prefix(b"\x1eouro-v2-build:")?
            .strip_suffix(b"\x1e")?;
        serde_json::from_slice(body).ok()
    }

    pub fn read(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut reader = BufReader::new(file.take(128 * 1024 * 1024));
        let mut record = vec![0x1e];
        while reader.read_until(0x1e, &mut record).ok()? > 0 {
            if let Some(build) = Self::parse(&record) {
                return Some(build);
            }
            record.truncate(1);
        }
        None
    }

    pub fn info(&self) -> Value {
        json!({"name": ENGINE_NAME, "version": self.version, "commit": self.commit,
               "main": self.main, "on_main": self.on_main, "dirty": self.dirty})
    }

    pub fn local_commit(&self) -> Result<&str, String> {
        let commit = self
            .commit
            .as_deref()
            .ok_or("this build has no Git commit")?;
        if self.main.as_deref() != Some(commit) || self.dirty != Some(false) {
            return Err(format!(
                "{commit:.12} was not built from a clean origin/main tip"
            ));
        }
        if self.inputs.is_none() {
            return Err("no local source receipt; rebuild from a clean origin/main tip".into());
        }
        Ok(commit)
    }

    /// Check the live upstream and the working tree containing the caller, not a build path.
    pub fn verify_main(&self) -> Result<String, String> {
        let commit = self.local_commit()?;
        let root = source::git(Path::new("."), &["rev-parse", "--show-toplevel"])
            .ok_or("run this from the source checkout")?;
        let engine = Path::new(root.trim_end()).join("engine");
        let url = source::upstream(&engine)
            .ok_or("origin must point to github.com/ourostack/ouroboros")?;
        let remote = source::git(
            &engine,
            &["ls-remote", "--exit-code", &url, "refs/heads/main"],
        )
        .ok_or("could not verify the current origin/main tip")?;
        if remote.split_whitespace().next() != Some(commit) {
            return Err(format!("origin/main has moved since build {commit:.12}"));
        }
        if source::git(&engine, &["rev-parse", "--verify", "HEAD"])
            .is_none_or(|s| s.trim() != commit)
            || source::dirty(&engine) != Some(false)
            || self.inputs != source::inputs(&engine)
        {
            return Err(format!(
                "the checkout no longer matches the clean inputs for {commit:.12}"
            ));
        }
        Ok(url)
    }

    /// Cargo can read a changed manifest before `build.rs` ever runs. Capture the expected
    /// inputs in a private checkout before starting Cargo, independently of the caller's stamp.
    pub fn checkout_main(&self, root: &Path) -> Result<String, String> {
        let url = self.verify_main()?;
        source::git(
            root,
            &[
                "clone",
                "--quiet",
                "--depth=64",
                "--no-tags",
                "--branch=main",
                "--",
                &url,
                ".",
            ],
        )
        .ok_or("could not check out origin/main for an isolated build")?;
        let engine = root.join("engine");
        let commit = self.local_commit()?;
        if source::git(&engine, &["rev-parse", "--verify", "HEAD"])
            .is_none_or(|s| s.trim() != commit)
            || source::dirty(&engine) != Some(false)
        {
            return Err("the isolated checkout does not match the verified origin/main tip".into());
        }
        source::inputs(&engine).ok_or_else(|| "could not read the isolated build inputs".into())
    }

    pub fn matches_snapshot(&self, root: &Path, inputs: &str) -> bool {
        let engine = root.join("engine");
        self.inputs.as_deref() == Some(inputs)
            && source::inputs(&engine) == self.inputs
            && source::dirty(&engine) == Some(false)
    }

    // Only name commits we can prove are missing, even away from a Git checkout.
    fn missing_from(&self, running: &Build) -> &[String] {
        let anchor = if running.on_main == Some(false)
            && self.on_main == Some(true)
            && !running
                .commit
                .as_ref()
                .is_some_and(|c| self.history.contains(c))
            && running
                .main
                .as_ref()
                .is_some_and(|tip| self.history.contains(tip))
        {
            &running.base
        } else {
            &running.commit
        };
        anchor
            .as_ref()
            .and_then(|sha| self.history.iter().position(|c| c == sha))
            .map_or(&[], |i| &self.history[..i])
    }
}

/// Capture the launch path before an update can change what `current_exe` resolves to.
pub(crate) struct Installation {
    path: PathBuf,
    started: std::fs::Metadata,
}

impl Installation {
    pub(crate) fn capture() -> Option<Self> {
        let path = std::env::current_exe().ok()?;
        Some(Self {
            started: path.metadata().ok()?,
            path,
        })
    }

    pub(crate) fn add_status(&self, data: &mut Value) {
        let running = Build::current();
        data["missing_commits"] = json!(running.missing);
        let Ok(now) = self.path.symlink_metadata() else {
            return;
        };
        if !now.is_file() {
            return;
        }
        let same =
            self.started.len() == now.len() && self.started.modified().ok() == now.modified().ok();
        #[cfg(unix)]
        let same = {
            use std::os::unix::fs::MetadataExt;
            same && self.started.ino() == now.ino() && self.started.dev() == now.dev()
        };
        if same {
            data["installed_engine"] = data["engine"].clone();
        } else if let Some(installed) = Build::read(&self.path) {
            data["installed_engine"] = installed.info();
            if installed
                .commit
                .as_ref()
                .is_some_and(|sha| running.history.contains(sha))
            {
                data["installed_commit_in_daemon"] = json!(true);
            }
            let missing = installed.missing_from(&running);
            if !missing.is_empty() {
                data["missing_commits"] = json!(missing);
            }
        }
    }
}
