//! Programs v2 can get for a new computer, shared across the agents on it.

use crate::exec::OutputOnceEnded;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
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

/// Whether `file` has been here for an hour, so nobody is still bringing it or about to get past a
/// passing fault with it, such as a full disk.
fn stale(file: &Path) -> bool {
    // 1 h: Claude 2027-01-01, longer than a download or a busy spell, short enough for a small disk; guess.
    const KEEP: Duration = Duration::from_secs(60 * 60);
    (std::fs::metadata(file).and_then(|f| f.modified()))
        .is_ok_and(|at| at.elapsed().is_ok_and(|ago| ago >= KEEP))
}

/// Whether this process had not met this archive yet.
fn first_met(archive: &Path) -> bool {
    static MET: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    let mut met = MET.lock().unwrap_or_else(PoisonError::into_inner);
    met.insert(archive.into())
}

fn why_file(to: &Path) -> PathBuf {
    to.with_extension("why")
}

/// The program `name`, also from a folder the daemon's own `PATH` lacks.
fn program(name: &str) -> PathBuf {
    std::env::split_paths(&crate::exec::tool_path())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| name.into())
}

/// What opens an archive.
struct Unpacker {
    tar: PathBuf,
    /// Unpacks `.xz` for a tar that can't.
    xz: Option<PathBuf>,
}

impl Unpacker {
    fn tar() -> PathBuf {
        let usual = Path::new("/usr/bin/tar");
        if usual.is_file() {
            usual.into()
        } else {
            program("tar")
        }
    }

    /// Whichever way opens a small `.tar.xz` here. Busybox's tar often can't read one by itself.
    /// The sample asks for a 256 MiB dictionary, as FFmpeg's builds do: BusyBox's own xz stops at 64.
    fn for_xz(tar: PathBuf, xz: PathBuf) -> Result<Self, String> {
        let io = |e| format!("could not try to open a .tar.xz in the temporary folder: {e}");
        let scratch = tempfile::tempdir().map_err(io)?;
        let sample = scratch.path().join("sample.tar.xz");
        std::fs::write(&sample, include_bytes!("sample.tar.xz")).map_err(io)?;
        let mut why = Vec::new();
        for xz in [None, Some(xz)] {
            let way = Self {
                tar: tar.clone(),
                xz,
            };
            let into = tempfile::tempdir_in(scratch.path()).map_err(io)?;
            match way.unpack(&sample, into.path()) {
                Ok(()) if into.path().join("sample/ok").is_file() => return Ok(way),
                Ok(()) => why.push("nothing came out".into()),
                Err(e) => why.push(e),
            }
        }
        Err(format!(
            "this computer cannot open the .tar.xz it needs, so it was not downloaded; install \
             XZ Utils (BusyBox's own xz is not enough) (tar alone: {}; with xz: {})",
            why[0], why[1]
        ))
    }

    fn unpack(&self, archive: &Path, into: &Path) -> Result<(), String> {
        let mut tar = Command::new(&self.tar);
        // GNU tar starts xz itself.
        tar.env("PATH", crate::exec::tool_path());
        let from = if self.xz.is_some() {
            Path::new("-")
        } else {
            archive
        };
        tar.arg("-xf").args([from, Path::new("-C"), into]);
        let no_start = |name: &str, e| format!("{name} could not start: {e}");
        let said = |out: &std::process::Output| {
            let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            if said.is_empty() {
                out.status.to_string()
            } else {
                said
            }
        };
        let Some(xz) = &self.xz else {
            let out = (tar.output_once_ended()).map_err(|e| no_start("tar", e))?;
            return (out.status.success().then_some(())).ok_or_else(|| said(&out));
        };
        let mut xz = Command::new(xz)
            .arg("-dc")
            .arg(archive)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| no_start("xz", e))?;
        let bytes = xz.stdout.take().map_or_else(Stdio::null, Stdio::from);
        let out = tar.stdin(bytes).output();
        // Closes this process's end of the pipe, so an xz that tar stopped reading ends too.
        drop(tar);
        let xz = xz.wait_with_output().map_err(|e| e.to_string())?;
        let out = out.map_err(|e| no_start("tar", e))?;
        let failed = [("xz", &xz), ("tar", &out)];
        let failed = failed.iter().filter(|(_, out)| !out.status.success());
        let failed: Vec<_> = failed
            .map(|(name, out)| format!("{name}: {}", said(out)))
            .collect();
        (failed.is_empty().then_some(())).ok_or_else(|| failed.join("; "))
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
        self.note(to, self.download(to))
    }

    /// Keeps why the last try for `to` failed beside it, for doctor, which is another process.
    pub fn note(&self, to: &Path, got: Result<(), String>) -> Result<(), String> {
        let _ = match &got {
            Ok(()) => std::fs::remove_file(why_file(to)),
            // It is there already: a try every minute needn't write to the disk each time.
            Err(why) if self.waiting(to) == Waiting::Failed(why.clone()) => Ok(()),
            Err(why) => std::fs::write(why_file(to), why),
        };
        got
    }

    fn hold_file(&self, to: &Path) -> PathBuf {
        to.with_file_name(format!("{}.held", self.sha256))
    }

    /// Why all of it came and was no use, if that was lately. Each new try would cost the whole
    /// download.
    fn held(&self, to: &Path) -> Option<String> {
        // 24 h: Claude 2027-01-01, one wasted download of 50 MB a day, not one a minute; guess, not measured.
        const HOLD: Duration = Duration::from_secs(24 * 60 * 60);
        let file = self.hold_file(to);
        let since = std::fs::metadata(&file).ok()?.modified().ok()?;
        // A time still to come is from before the clock was set right, so it holds nothing.
        since.elapsed().ok().filter(|ago| *ago < HOLD)?;
        // A full disk can leave it empty.
        (std::fs::read_to_string(file).ok()).filter(|why| !why.is_empty())
    }

    fn hold(&self, to: &Path, why: String) -> String {
        let file = self.hold_file(to);
        let why = format!(
            "{why}; not downloaded again for a day, or until {} is deleted",
            file.display()
        );
        let _ = std::fs::write(file, &why);
        why
    }

    /// Removes what an unfinished download for `to` left. The caller holds the lock its installs take.
    pub fn clear(&self, to: &Path) {
        let files = [self.archive(to), self.part(to)];
        for file in files.iter().filter(|file| stale(file)) {
            let _ = std::fs::remove_file(file);
        }
        // Another agent rests between its tries without the lock, and goes on with what it has.
        if files.iter().any(|file| file.exists()) {
            return;
        }
        // Another agent may still want it, so the day it waits goes on.
        if self.held(to).is_none() {
            let _ = std::fs::remove_file(self.hold_file(to));
            let _ = std::fs::remove_file(why_file(to));
        }
    }

    /// Whether [`Self::clear`] has something to remove.
    pub fn left_over(&self, to: &Path) -> bool {
        [
            self.archive(to),
            self.part(to),
            self.hold_file(to),
            why_file(to),
        ]
        .iter()
        .any(|file| file.exists())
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
        self.download_with(to, &mut Command::new(program("curl")))
    }

    fn download_with(&self, to: &Path, curl: &mut Command) -> Result<(), String> {
        /// Held while downloading, so whoever comes next finds the file there.
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _one = (ONE_AT_A_TIME.lock()).unwrap_or_else(PoisonError::into_inner);
        if to.is_file() {
            return Ok(());
        }
        if let Some(why) = self.held(to) {
            return Err(why);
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
            let out = curl
                .args(["-fsSL", "--speed-limit", "1", "--speed-time", "60", "-C"])
                .args([&have, &self.url])
                .output_to_once_ended(&mut file)
                .map_err(io)?;
            // On the disk before it gets its name, so losing power leaves no broken program.
            file.sync_all().map_err(io)?;
            if !out.status.success() {
                return Err(fail(String::from_utf8_lossy(&out.stderr).trim().into()));
            }
            if !self.is(&part) {
                if to.is_file() {
                    return Ok(());
                }
                let why = fail("what came is not the file it should be".into());
                // Bytes from an earlier try may have been the wrong ones, so that gets one clean try.
                let all_new = have == "0" && part.is_file();
                let _ = std::fs::remove_file(&part);
                return Err(if all_new { self.hold(to, why) } else { why });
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
        })?;
        let _ = std::fs::remove_file(self.hold_file(to));
        Ok(())
    }

    /// Downloads an archive and puts the one folder in it at `to`, whole or not at all.
    fn unpack(&self, to: &Path) -> Result<(), String> {
        self.note(to, self.download_and_unpack(to, None))
    }

    /// Check the extracted programs before making them visible to another agent.
    pub fn unpack_checked(&self, to: &Path, check: CheckPrograms) -> Result<(), String> {
        self.note(to, self.download_and_unpack(to, Some(check)))
    }

    fn download_and_unpack(&self, to: &Path, check: Option<CheckPrograms>) -> Result<(), String> {
        let archive = self.archive(to);
        if let Some(why) = self.held(to) {
            return Err(why);
        }
        // Before the download, which is no use to a computer that can't open it.
        let unpacker = if self.url.ends_with(".tar.xz") {
            Unpacker::for_xz(Unpacker::tar(), program("xz")).inspect_err(|_| {
                if stale(&archive) {
                    let _ = std::fs::remove_file(&archive);
                }
            })?
        } else {
            Unpacker {
                tar: Unpacker::tar(),
                xz: None,
            }
        };
        let left_before = first_met(&archive);
        // An earlier try may have left it here.
        if !self.is(&archive) {
            if let Err(e) = std::fs::remove_file(&archive)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(format!("could not remove {}: {e}", archive.display()));
            }
            self.download(&archive)?;
            if !self.is(&archive) {
                return Err(format!(
                    "{} is not the file it should be",
                    archive.display()
                ));
            }
        } else if left_before {
            // Its hour starts again: an overnight pause after one failure says nothing about this try.
            let _ = (std::fs::File::options().write(true).open(&archive))
                .and_then(|file| file.set_modified(std::time::SystemTime::now()));
        }
        let unpacked = (|| {
            let io = |e: std::io::Error| e.to_string();
            let scratch = tempfile::tempdir_in(to.parent().unwrap_or(to)).map_err(io)?;
            unpacker.unpack(&archive, scratch.path())?;
            let mut inside = std::fs::read_dir(scratch.path()).map_err(io)?;
            let (Some(made), None) = (inside.next(), inside.next()) else {
                return Err("it does not hold one folder".to_owned());
            };
            let made = made.map_err(io)?.path();
            if let Some(check) = check {
                check(&made)?;
                // The caller holds the installation lock. Keep a damaged pair in place
                // until its replacement is verified, and restore it if publication fails.
                if to.try_exists().map_err(io)? {
                    let backup = tempfile::tempdir_in(to.parent().unwrap_or(to)).map_err(io)?;
                    let old = backup.path().join("previous");
                    std::fs::rename(to, &old).map_err(io)?;
                    if let Err(error) = std::fs::rename(&made, to) {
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
            std::fs::rename(made, to).map_err(io)
        })();
        if unpacked.is_ok() {
            let _ = std::fs::remove_file(&archive);
            let _ = std::fs::remove_file(self.hold_file(to));
        }
        unpacked.map_err(|e| {
            let why = format!("could not unpack {}: {e}", archive.display());
            // The next tries use the same archive, for an hour. After that it is
            // more likely to go on failing than to pass, and the disk may be small.
            if stale(&archive) {
                let _ = std::fs::remove_file(&archive);
                self.hold(to, why)
            } else {
                why
            }
        })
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
    fn a_download_ends_with_curl_not_an_inherited_writer() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let destination = dir.path().join("download");
        let holder = dir.path().join("holder");
        let bytes = vec![b'x'; 300_000];
        std::fs::write(&source, &bytes).unwrap();
        let download = Download {
            url: format!("file://{}", source.display()),
            sha256: format!("{:x}", Sha256::digest(&bytes)),
        };
        let mut curl = Command::new("/bin/sh");
        curl.args([
            "-c",
            "sleep 60 & echo $! > \"$1\"; shift; exec /usr/bin/curl \"$@\"",
            "curl-with-inherited-output",
        ])
        .arg(&holder);
        let to = destination.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = tx.send(download.download_with(&to, &mut curl));
        });
        // A 20-second test watchdog, chosen for loaded GitHub Macs by the #5167 author on
        // 2026-12-30; not a download limit. The writer deliberately outlives that budget.
        let got = rx.recv_timeout(Duration::from_secs(20));
        let pid = std::fs::read_to_string(&holder).unwrap();
        let pid = pid.trim();
        let alive = Command::new("/bin/kill")
            .args(["-0", pid])
            .status()
            .unwrap();
        Command::new("/bin/kill")
            .args(["-KILL", pid])
            .status()
            .unwrap();
        worker.join().unwrap();
        assert!(alive.success(), "nothing held curl's output open");
        assert!(
            got.is_ok(),
            "download waited for an inherited writer: {got:?}"
        );
        assert_eq!(got.unwrap(), Ok(()));
        assert_eq!(std::fs::read(&destination).unwrap(), bytes);
    }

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
        let mut files = left();
        files.sort();
        assert_eq!(files, ["node.tar.gz", "node.why"]);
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

    /// A program folder packed as `pair.tar.gz`, and where it is to go.
    fn packed(home: &Path) -> (Download, PathBuf) {
        std::fs::create_dir_all(home.join("release/bin")).unwrap();
        std::fs::write(home.join("release/bin/ffmpeg"), "ffmpeg").unwrap();
        let archive = home.join("pair.tar.gz");
        let made = Command::new("tar")
            .args([Path::new("-czf"), &archive, Path::new("-C"), home])
            .arg("release")
            .status();
        assert!(made.unwrap().success());
        let bytes = std::fs::read(&archive).unwrap();
        let build = Download {
            url: format!("file://{}", archive.display()),
            sha256: format!("{:x}", Sha256::digest(bytes)),
        };
        (build, home.join("tools/pair"))
    }

    fn left(to: &Path) -> Vec<String> {
        let files = std::fs::read_dir(to.parent().unwrap()).unwrap();
        let mut names: Vec<_> = files
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn an_archive_that_cannot_be_used_leaves_the_disk_and_is_not_downloaded_again_for_a_day() {
        let home = tempfile::tempdir().unwrap();
        let (build, to) = packed(home.path());
        let failed = || {
            build
                .unpack_checked(&to, |_| Err("cannot start ffprobe".into()))
                .unwrap_err()
        };
        // Within the hour it may pass, as on a full disk, so the next try has the archive.
        std::fs::create_dir_all(home.path().join("tools")).unwrap();
        std::fs::copy(home.path().join("pair.tar.gz"), build.archive(&to)).unwrap();
        age(&build.archive(&to), 24 * 3600);
        // One from before this daemon started gets its own hour.
        for _ in 0..2 {
            let why = failed();
            assert_eq!(left(&to), ["pair.tar.gz", "pair.why"]);
            assert!(!why.contains(".held"), "{why}");
        }
        age(&build.archive(&to), 3600);
        let why = failed();
        let held = format!("{}.held", build.sha256);
        assert!(why.contains("cannot start ffprobe"), "{why}");
        assert!(why.contains(&held), "says how to try sooner: {why}");
        assert_eq!(left(&to), [held.clone(), "pair.why".into()]);

        // Were it to download now, it would say that the file is gone.
        let source = home.path().join("pair.tar.gz");
        std::fs::rename(&source, home.path().join("away")).unwrap();
        assert_eq!(build.unpack_checked(&to, |_| Ok(())), Err(why.clone()));
        assert_eq!(build.waiting(&to), Waiting::Failed(why));

        // Neither a day later nor after the clock was set back does it still hold.
        std::fs::rename(home.path().join("away"), &source).unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        for at in [
            std::time::SystemTime::now() - day,
            std::time::SystemTime::now() + day,
        ] {
            let _ = std::fs::remove_dir_all(&to);
            build.hold(&to, "no use".into());
            let file = std::fs::File::options()
                .write(true)
                .open(home.path().join("tools").join(&held))
                .unwrap();
            file.set_modified(at).unwrap();
            build.unpack_checked(&to, |_| Ok(())).unwrap();
            assert_eq!(left(&to), ["pair"]);
        }
        // One that a full disk left empty gives no reason, so it holds nothing.
        std::fs::remove_dir_all(&to).unwrap();
        std::fs::write(home.path().join("tools").join(&held), "").unwrap();
        build.unpack_checked(&to, |_| Ok(())).unwrap();
    }

    #[test]
    fn a_wrong_archive_that_cannot_be_removed_is_never_unpacked() {
        let home = tempfile::tempdir().unwrap();
        let (build, to) = packed(home.path());
        std::fs::create_dir_all(build.archive(&to)).unwrap();
        let why = build.unpack(&to).unwrap_err();
        assert!(why.contains("could not remove"), "{why}");
        assert!(!to.exists());
    }

    /// Makes `file` look as if it was last written `secs` ago.
    fn age(file: &Path, secs: u64) {
        let then = std::time::SystemTime::now() - Duration::from_secs(secs);
        let file = std::fs::File::options().write(true).open(file).unwrap();
        file.set_modified(then).unwrap();
    }

    #[test]
    fn wrong_bytes_are_downloaded_once_more_only_if_part_of_them_was_there_before() {
        let home = tempfile::tempdir().unwrap();
        let (mut build, to) = packed(home.path());
        build.sha256 = "0".repeat(64);
        std::fs::create_dir_all(home.path().join("tools")).unwrap();
        std::fs::write(build.part(&to), "x").unwrap();
        let held = format!("{}.held", build.sha256);
        build.unpack_checked(&to, |_| Ok(())).unwrap_err();
        assert_eq!(left(&to), ["pair.why"]);
        let why = build.unpack_checked(&to, |_| Ok(())).unwrap_err();
        assert_eq!(left(&to), [held, "pair.why".into()]);
        std::fs::remove_file(home.path().join("pair.tar.gz")).unwrap();
        assert_eq!(build.unpack_checked(&to, |_| Ok(())), Err(why));
    }

    /// A program that is this shell script.
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        // Written by a child, so no other test's child can hold it open for writing (ETXTBSY).
        let write = r#"printf '#!/bin/sh\n%s\n' "$2" > "$1" && chmod +x "$1""#;
        let made = Command::new("/bin/sh")
            .args(["-c", write, "sh"])
            .arg(&path)
            .arg(body)
            .status();
        assert!(made.unwrap().success());
        path
    }

    #[test]
    fn a_tar_that_cannot_read_xz_gets_the_bytes_from_xz_and_without_either_it_says_so() {
        let home = tempfile::tempdir().unwrap();
        let tar = Unpacker::tar();
        let plain = format!(
            r#"[ "$2" = - ] && exec {} "$@"; echo "tar: invalid tar magic" >&2; exit 1"#,
            tar.display()
        );
        let plain = script(home.path(), "tar", &plain);
        // A Mac has no xz of its own, but its tar can repack one.
        let xz = if cfg!(target_os = "macos") {
            script(home.path(), "xz", r#"exec /usr/bin/tar -cf - "@$2""#)
        } else {
            program("xz")
        };
        // The header's LZMA2 filter, with 256 MiB: a smaller one opens where the real ones don't.
        let asks = |bytes: &[u8]| bytes.windows(3).any(|w| w == [0x21, 1, 32]);
        assert!(asks(include_bytes!("sample.tar.xz")));
        let way = Unpacker::for_xz(tar, "/no/xz".into()).unwrap();
        assert!(way.xz.is_none(), "a tar that reads it needs no help");
        let way = Unpacker::for_xz(plain.clone(), xz.clone()).unwrap();
        assert_eq!(way.xz, Some(xz));

        let why = |tar: &Path, xz: &Path| Unpacker::for_xz(tar.into(), xz.into()).err().unwrap();
        let said = why(&plain, Path::new("/no/xz"));
        for words in [
            "invalid tar magic",
            "xz could not start",
            "install XZ Utils",
        ] {
            assert!(said.contains(words), "{said}");
        }
        let broken = script(home.path(), "broken", "echo corrupt >&2; exit 1");
        let said = why(&plain, &broken);
        assert!(said.contains("xz: corrupt"), "{said}");
        // A tar that stops at once leaves xz with nobody to write to.
        let deaf = script(home.path(), "deaf", "exit 3");
        let endless = script(home.path(), "endless", "while :; do echo more; done");
        let said = why(&deaf, &endless);
        assert!(said.contains("tar: exit status: 3"), "{said}");
    }

    #[test]
    fn what_an_unfinished_download_left_is_cleared_but_a_days_wait_goes_on() {
        let home = tempfile::tempdir().unwrap();
        let (build, to) = packed(home.path());
        std::fs::create_dir_all(home.path().join("tools")).unwrap();
        assert!(!build.left_over(&to));
        let held = build.hold(&to, "no use".into());
        build.note(&to, Err(held)).unwrap_err();
        let files = [build.part(&to), build.archive(&to)];
        for file in &files {
            std::fs::write(file, "bytes").unwrap();
        }
        build.clear(&to);
        assert_eq!(left(&to).len(), 4, "another agent may be at it");
        for file in &files {
            age(file, 3600);
        }
        build.clear(&to);
        let hold = format!("{}.held", build.sha256);
        assert_eq!(left(&to), [hold, "pair.why".into()]);
        let hold = std::fs::File::options()
            .write(true)
            .open(build.hold_file(&to))
            .unwrap();
        hold.set_modified(std::time::UNIX_EPOCH).unwrap();
        assert!(build.left_over(&to));
        build.clear(&to);
        assert!(left(&to).is_empty());
    }

    #[test]
    fn the_same_failure_is_written_once() {
        let home = tempfile::tempdir().unwrap();
        let (build, to) = packed(home.path());
        std::fs::create_dir_all(home.path().join("tools")).unwrap();
        let why = home.path().join("tools/pair.why");
        let written = || std::fs::metadata(&why).unwrap().modified().unwrap();
        build.note(&to, Err("no network".into())).unwrap_err();
        let file = std::fs::File::options().write(true).open(&why).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
        build.note(&to, Err("no network".into())).unwrap_err();
        assert_eq!(written(), std::time::UNIX_EPOCH);
        // Bytes that came since would read as a download under way.
        std::fs::write(build.part(&to), "some").unwrap();
        build.note(&to, Err("no network".into())).unwrap_err();
        assert_ne!(written(), std::time::UNIX_EPOCH);
    }
}
