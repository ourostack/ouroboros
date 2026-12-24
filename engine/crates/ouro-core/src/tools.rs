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

    /// Downloads an archive and puts the one folder in it at `to`, whole or not at all.
    fn unpack(&self, to: &Path) -> Result<(), String> {
        let archive = to.with_extension("tar.gz");
        self.fetch(&archive)?;
        let scratch = to.with_extension(std::process::id().to_string());
        let unpacked = std::fs::create_dir_all(&scratch)
            .and_then(|()| {
                Command::new("/usr/bin/tar")
                    .args(["--strip-components", "1", "-xzf"])
                    .args([&archive, Path::new("-C"), &scratch])
                    .stdin(Stdio::null())
                    .output()
            })
            .and_then(|out| {
                if out.status.success() {
                    std::fs::rename(&scratch, to)
                } else {
                    Err(std::io::Error::other(
                        String::from_utf8_lossy(&out.stderr).trim().to_owned(),
                    ))
                }
            });
        let _ = std::fs::remove_dir_all(&scratch);
        let _ = std::fs::remove_file(&archive);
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
        assert_eq!(left(), [""; 0]);

        let tools = tools(&archive);
        assert!(tools.can_get("node"));
        tools.get("node").unwrap();
        assert!(!tools.can_get("node"));
        assert_eq!(left(), ["node"]);
        // `npm` is a link inside the folder, and still leads to its program.
        let npm = tools.find("npm").unwrap();
        assert_eq!(std::fs::read_to_string(npm).unwrap(), "node");
        std::fs::remove_dir_all(&home).unwrap();
    }
}
