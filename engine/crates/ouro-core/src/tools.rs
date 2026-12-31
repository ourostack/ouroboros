//! Programs v2 can get for a new computer, shared across the agents on it.

use crate::exec::OutputOnceEnded;
use sha2::{Digest, Sha256};
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// Where downloads go: outside every bundle, for all the agents on this computer.
pub fn folder() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".ouro-cli/tools"))
}

/// Node.js's own build, which brings `npm` and `npx` too. Its checksums are nodejs.org's.
fn node() -> Download {
    let (arch, sha256) = if cfg!(target_arch = "aarch64") {
        (
            "arm64",
            "a729e07b7a04780eaf657544ab0a6d6c25a64a06f835cbc4caf50d9fe4126e14",
        )
    } else {
        (
            "x64",
            "584e8ea7a28ae61bd74d550c23883026b6febf7c0def35588a0ff62128875272",
        )
    };
    Download {
        url: format!("https://nodejs.org/dist/v24.24.0/node-v24.24.0-darwin-{arch}.tar.gz"),
        sha256: sha256.into(),
    }
}

fn why_file(to: &Path) -> PathBuf {
    to.with_extension("why")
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
                ("node", node()),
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

    /// How the download of `name` is going, if it is missing and [`Self::get`] can change that.
    pub fn waiting(&self, name: &str) -> Option<Waiting> {
        let (_, build) = (self.builds.iter()).find(|(built, _)| *built == name)?;
        let to = self.dirs.last()?.join(name);
        self.can_get(name).then(|| build.waiting(&to))
    }

    /// [`Download::begun`], for the program `name`.
    pub fn begun(&self, name: &str) -> bool {
        (self.builds.iter().find(|(built, _)| *built == name))
            .zip(self.dirs.last())
            .is_some_and(|((_, build), dir)| build.begun(&dir.join(name)))
    }

    /// Downloads `name` if this computer lacks it.
    pub fn get(&self, name: &str) -> Result<(), String> {
        match (self.builds.iter().find(|(built, _)| *built == name)).zip(self.dirs.last()) {
            Some(((_, build), dir)) if self.can_get(name) => {
                if build.url.ends_with(".tar.gz") {
                    let to = dir.join(name);
                    // Another agent's daemon may have put it there first, and cleaned up.
                    build
                        .unpack(&to)
                        .or_else(|why| to.is_dir().then_some(()).ok_or(why))
                } else {
                    build.fetch(&dir.join(name))
                }
            }
            _ => self.find(name).map(drop),
        }
    }
}

/// Where the download of a missing file stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Waiting {
    /// Its bytes are coming in; this many are here.
    Coming(u64),
    /// The last try failed, and this is why.
    Failed(String),
    NotStarted,
}

/// A file to download, known by its content.
#[derive(Debug, Clone)]
pub struct Download {
    pub url: String,
    pub sha256: String,
}

type CheckPrograms = fn(&Path) -> Result<(), String>;

impl Download {
    /// Puts the file at `to`. Its bytes collect in a `.part` file beside it, so a download that was
    /// cut off goes on from where it stopped. They come through this process, so `curl` ends when it does.
    pub fn fetch(&self, to: &Path) -> Result<(), String> {
        Self::note(to, self.download(to))
    }

    /// Keeps why the last try for `to` failed beside it, for doctor, which is another process.
    pub fn note(to: &Path, got: Result<(), String>) -> Result<(), String> {
        let _ = match &got {
            Ok(()) => std::fs::remove_file(why_file(to)),
            Err(why) => std::fs::write(why_file(to), why),
        };
        got
    }

    /// How getting the missing file at `to` is going.
    pub fn waiting(&self, to: &Path) -> Waiting {
        /// Several tries' worth, so a slow or flaky connection that gets on isn't called stuck.
        /// Claude 2026-12-23; guess, not measured.
        const LATELY: Duration = Duration::from_secs(300);
        let failure = why_file(to);
        let why = (std::fs::read_to_string(&failure).ok()).filter(|why| !why.is_empty());
        // A failed transfer may have left fresh bytes to resume from. Only newer bytes
        // show that the next attempt is making progress.
        let failed_at = why
            .as_ref()
            .and_then(|_| std::fs::metadata(failure).ok()?.modified().ok());
        // An archive has its own name while it is unpacked.
        let here = [self.part(to), self.archive(to)]
            .iter()
            .find_map(|file| std::fs::metadata(file).ok())
            .filter(|file| file.len() > 0 || why.is_none())
            .filter(|file| {
                file.modified().is_ok_and(|at| {
                    failed_at.is_none_or(|failed| at > failed)
                        && at.elapsed().is_ok_and(|ago| ago < LATELY)
                })
            });
        match here {
            Some(file) => Waiting::Coming(file.len()),
            None => why.map_or(Waiting::NotStarted, Waiting::Failed),
        }
    }

    /// Whether a try for `to` was cut off or failed, so there is something to go on with.
    pub fn begun(&self, to: &Path) -> bool {
        !to.is_file() && (self.part(to).exists() || why_file(to).exists())
    }

    fn part(&self, to: &Path) -> PathBuf {
        to.with_file_name(format!("{}.part", self.sha256))
    }

    fn archive(&self, to: &Path) -> PathBuf {
        to.with_extension(if self.url.ends_with(".tar.xz") {
            "tar.xz"
        } else {
            "tar.gz"
        })
    }

    fn download(&self, to: &Path) -> Result<(), String> {
        /// Held while downloading, so whoever comes next finds the file there.
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _one = (ONE_AT_A_TIME.lock()).unwrap_or_else(PoisonError::into_inner);
        if to.is_file() {
            return Ok(());
        }
        let name = to.file_name().unwrap_or_default().to_string_lossy();
        let fail = |why: String| format!("could not download {name}: {why}");
        let part = self.part(to);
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
        // Another agent's daemon may have finished the same file and named it first.
        std::fs::rename(&part, to).or_else(|e| match to.is_file() {
            true => Ok(()),
            false => Err(fail(e.to_string())),
        })
    }

    /// Downloads an archive and puts the one folder in it at `to`, whole or not at all.
    fn unpack(&self, to: &Path) -> Result<(), String> {
        Self::note(to, self.download_and_unpack(to, None))
    }

    /// Check the extracted programs before making them visible to another agent.
    pub fn unpack_checked(&self, to: &Path, check: CheckPrograms) -> Result<(), String> {
        Self::note(to, self.download_and_unpack(to, Some(check)))
    }

    fn download_and_unpack(&self, to: &Path, check: Option<CheckPrograms>) -> Result<(), String> {
        let archive = self.archive(to);
        // The caller locks checked installs. Recheck the saved archive on each
        // retry so a missing local dependency (such as xz) costs no more downloads.
        let cached = check.is_some() && archive.is_file();
        if !cached || !self.is(&archive) {
            if cached {
                std::fs::remove_file(&archive)
                    .map_err(|e| format!("could not replace {}: {e}", archive.display()))?;
            }
            self.download(&archive)?;
            if !self.is(&archive) {
                let _ = std::fs::remove_file(&archive);
                return Err(format!("archive checksum mismatch: {}", archive.display()));
            }
        }
        let unpacked = (|| {
            let io = |e: std::io::Error| e.to_string();
            let scratch = tempfile::tempdir_in(to.parent().unwrap_or(to)).map_err(io)?;
            let out = Command::new("/usr/bin/tar")
                .args(["--strip-components", "1", "-xf"])
                .args([&archive, Path::new("-C"), scratch.path()])
                .output_once_ended()
                .map_err(|e| format!("tar could not start: {e}"))?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
            }
            if let Some(check) = check {
                check(scratch.path())?;
                // The caller holds the installation lock. Keep a damaged pair in place
                // until its replacement is verified, and restore it if publication fails.
                if to.try_exists().map_err(io)? {
                    let backup = tempfile::tempdir_in(to.parent().unwrap_or(to)).map_err(io)?;
                    let old = backup.path().join("previous");
                    std::fs::rename(to, &old).map_err(io)?;
                    if let Err(error) = std::fs::rename(scratch.path(), to) {
                        let saved = backup.keep();
                        std::fs::rename(&old, to).map_err(|e| {
                            format!("{error}; could not restore {}: {e}", old.display())
                        })?;
                        let _ = std::fs::remove_dir(saved);
                        return Err(io(error));
                    }
                    return Ok(());
                }
            }
            std::fs::rename(scratch.path(), to).map_err(io)
        })();
        if unpacked.is_ok() || check.is_none() {
            let _ = std::fs::remove_file(&archive);
        }
        unpacked.map_err(|e| format!("could not unpack {}: {e}", archive.display()))
    }

    fn is(&self, file: &Path) -> bool {
        let mut hash = Sha256::new();
        std::fs::File::open(file)
            .and_then(|mut f| std::io::copy(&mut f, &mut hash))
            .is_ok_and(|_| format!("{:x}", hash.finalize()) == self.sha256)
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_comes_in_an_archive_is_unpacked_whole_or_not_at_all() {
        let home = std::env::temp_dir().join(format!("ouro-unpack-{}", std::process::id()));
        let made = home.join("node-v1/bin");
        std::fs::create_dir_all(&made).unwrap();
        std::fs::write(made.join("node"), "node").unwrap();
        std::os::unix::fs::symlink("node", made.join("npm")).unwrap();
        let archive = home.join("node-v1.tar.gz");
        let packed = Command::new("tar")
            .args([Path::new("-czf"), &archive, Path::new("-C"), &home])
            .arg("node-v1")
            .status();
        assert!(packed.unwrap().success());
        let sum = |file: &Path| format!("{:x}", Sha256::digest(std::fs::read(file).unwrap()));
        let tools = |file: &Path| Tools {
            dirs: vec![home.join("tools/node/bin"), home.join("tools")],
            builds: vec![(
                "node",
                Download {
                    url: format!("file://{}", file.display()),
                    sha256: sum(file),
                },
            )],
        };
        let left = || {
            let files = std::fs::read_dir(home.join("tools")).unwrap();
            files
                .map(|f| f.unwrap().file_name().into_string().unwrap())
                .collect::<Vec<_>>()
        };

        let broken = home.join("broken.tar.gz");
        std::fs::write(&broken, "not an archive").unwrap();
        let why = tools(&broken).get("node").unwrap_err();
        assert!(why.contains("could not unpack"), "{why}");
        assert_eq!(left(), ["node.why"]);
        assert_eq!(tools(&broken).waiting("node"), Some(Waiting::Failed(why)));

        let tools = tools(&archive);
        let part = home
            .join("tools")
            .join(format!("{}.part", tools.builds[0].1.sha256));
        let failure = std::fs::File::open(home.join("tools/node.why")).unwrap();
        std::fs::write(&part, "stopped here").unwrap();
        failure.set_modified(std::time::SystemTime::now()).unwrap();
        assert!(matches!(tools.waiting("node"), Some(Waiting::Failed(_))));
        // After a failed try, an empty file only says that another one began.
        failure.set_modified(std::time::UNIX_EPOCH).unwrap();
        std::fs::write(&part, "").unwrap();
        assert!(matches!(tools.waiting("node"), Some(Waiting::Failed(_))));
        std::fs::write(&part, "some").unwrap();
        assert_eq!(tools.waiting("node"), Some(Waiting::Coming(4)));
        std::fs::remove_file(&part).unwrap();
        tools.get("node").unwrap();
        assert_eq!(tools.waiting("node"), None);
        assert_eq!(left(), ["node"]);
        // `npm` is a link inside the folder, and still leads to its program.
        let npm = tools.find("npm").unwrap();
        assert_eq!(std::fs::read_to_string(npm).unwrap(), "node");
        std::fs::remove_dir_all(&home).unwrap();
    }
}
