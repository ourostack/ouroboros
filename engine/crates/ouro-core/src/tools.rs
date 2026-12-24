//! Programs v2 needs that a new Mac lacks. One a person installed is used as it is; a missing one
//! is downloaded, so an agent works on a Mac it just moved to with nobody installing anything.

use sha2::{Digest, Sha256};
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};

/// Where downloads go: outside every bundle, for all the agents on this computer.
pub(crate) fn folder() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".ouro-cli/tools"))
}

/// The programs on this computer, and those it can get.
#[derive(Debug, Clone)]
pub struct Tools {
    /// The folders looked in, in order; downloads go in the last one.
    pub dirs: Vec<PathBuf>,
    pub builds: Vec<(&'static str, Download)>,
}

impl Tools {
    pub fn of_this_computer() -> Self {
        // Each is built and published by the workflow its release is named for.
        let build = |name, release: &str, sha256: &str| {
            let url = format!(
                "https://github.com/ourostack/ouroboros/releases/download/{release}/{name}"
            );
            let sha256 = sha256.into();
            (name, Download { url, sha256 })
        };
        let mut builds = Vec::new();
        if cfg!(target_os = "macos") {
            builds = vec![
                build(
                    "whisper-cli",
                    "whisper-cli-1.9.6",
                    "fe8ad31a0705cccbcdeffe3608a1fa807c2378f0b80549b8d0bdbecca4fe91ba",
                ),
                build(
                    "ffmpeg",
                    "ffmpeg-9.1",
                    "f0dc3b94c3133cee00ff193a3299df3d6e4dd332c448459f74eecc052a208d7f",
                ),
                build(
                    "ffprobe",
                    "ffmpeg-9.1",
                    "aa327ee578837d8501f6e7c6daec9fb7ea734d76fcba0a31cc23ac8fbbb818ff",
                ),
            ];
        }
        Self {
            dirs: std::env::split_paths(&crate::exec::tool_path()).collect(),
            builds,
        }
    }

    pub fn find(&self, name: &str) -> Result<PathBuf, String> {
        (self.dirs.iter().map(|dir| dir.join(name)))
            .find(|path| path.is_file())
            .ok_or_else(|| format!("{name} is not installed"))
    }

    /// Whether `name` is missing and [`Self::get`] can change that.
    pub fn can_get(&self, name: &str) -> bool {
        self.find(name).is_err() && self.builds.iter().any(|(built, _)| *built == name)
    }

    /// Downloads `name` if this computer lacks it.
    pub fn get(&self, name: &str) -> Result<(), String> {
        match (self.builds.iter().find(|(built, _)| *built == name)).zip(self.dirs.last()) {
            Some(((_, build), dir)) if self.can_get(name) => build.fetch(&dir.join(name)),
            _ => self.find(name).map(drop),
        }
    }
}

/// A file to download, known by its content.
#[derive(Debug, Clone)]
pub struct Download {
    pub url: String,
    pub sha256: String,
}

impl Download {
    /// Puts the file at `to`. Its bytes collect in a `.part` file beside it, so a download that was
    /// cut off goes on from where it stopped. They come through this process, so `curl` ends when it does.
    pub fn fetch(&self, to: &Path) -> Result<(), String> {
        /// Held while downloading, so whoever comes next finds the file there.
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _one = (ONE_AT_A_TIME.lock()).unwrap_or_else(PoisonError::into_inner);
        if to.is_file() {
            return Ok(());
        }
        let name = to.file_name().unwrap_or_default().to_string_lossy();
        let fail = |why: String| format!("could not download {name}: {why}");
        let part = to.with_file_name(format!("{}.part", self.sha256));
        if !self.is(&part) {
            let io = |e: std::io::Error| fail(e.to_string());
            std::fs::create_dir_all(to.parent().unwrap_or(to)).map_err(io)?;
            // Not appending: another agent's daemon may be writing these same bytes, at these places.
            let mut file = std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&part)
                .map_err(io)?;
            let have = file.seek(SeekFrom::End(0)).map_err(io)?.to_string();
            // A connection that brings nothing for a minute is dead: without this, curl waits on.
            let mut curl = Command::new("curl")
                .args(["-fsSL", "--speed-limit", "1", "--speed-time", "60", "-C"])
                .args([&have, &self.url])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| fail(format!("curl could not start: {e}")))?;
            let copied = match curl.stdout.take() {
                Some(mut bytes) => std::io::copy(&mut bytes, &mut file),
                None => Ok(0),
            }
            // On the disk before it gets its name, so losing power leaves no broken program.
            .and_then(|_| file.sync_all());
            let out = curl.wait_with_output().map_err(io)?;
            copied.map_err(io)?;
            if !out.status.success() {
                return Err(fail(String::from_utf8_lossy(&out.stderr).trim().into()));
            }
            if !self.is(&part) {
                if to.is_file() {
                    return Ok(());
                }
                let _ = std::fs::remove_file(&part);
                return Err(fail("what came is not the file it should be".into()));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755));
        }
        std::fs::rename(&part, to).map_err(|e| fail(e.to_string()))
    }

    fn is(&self, file: &Path) -> bool {
        let mut hash = Sha256::new();
        std::fs::File::open(file)
            .and_then(|mut f| std::io::copy(&mut f, &mut hash))
            .is_ok_and(|_| format!("{:x}", hash.finalize()) == self.sha256)
    }
}
