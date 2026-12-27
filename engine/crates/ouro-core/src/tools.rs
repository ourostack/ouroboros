//! Programs v2 needs that a new Mac lacks. One a person installed is used as it is; a missing one
//! is downloaded, so an agent works on a Mac it just moved to with nobody installing anything.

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

fn archive(to: &Path) -> PathBuf {
    to.with_extension("tar.gz")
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
        self.candidate(name).is_ok_and(|build| build.is_some())
    }

    fn candidate(&self, name: &str) -> Result<Option<(&Download, PathBuf)>, String> {
        let Some(((_, build), dir)) = self
            .builds
            .iter()
            .find(|(built, _)| *built == name)
            .zip(self.dirs.last())
        else {
            return Ok(None);
        };
        if self.find(name).is_ok() {
            return Ok(None);
        }
        let to = dir.join(name);
        if name == "whisper-cli" {
            match to.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("could not check {}: {e}", to.display())),
                Ok(_) if to.is_file() => return Ok(None),
                Ok(_) => {
                    return Err(format!(
                        "the whisper-cli path {} is occupied; move it aside to download whisper-cli",
                        to.display()
                    ));
                }
            }
        }
        Ok(Some((build, to)))
    }

    /// How the download of `name` is going, if it is missing and [`Self::get`] can change that.
    pub fn waiting(&self, name: &str) -> Option<Waiting> {
        match self.candidate(name) {
            Ok(None) => None,
            Err(why) => Some(Waiting::Failed(why)),
            Ok(Some((build, to))) if name == "whisper-cli" => Some(build.waiting_shared(&to)),
            Ok(Some((build, to))) => Some(build.waiting(&to)),
        }
    }

    /// Downloads `name` if this computer lacks it.
    pub fn get(&self, name: &str) -> Result<(), String> {
        match self.candidate(name)? {
            Some((build, to)) if build.url.ends_with(".tar.gz") => {
                // Another agent's daemon may have put it there first, and cleaned up.
                build
                    .unpack(&to)
                    .or_else(|why| to.is_dir().then_some(()).ok_or(why))
            }
            Some((build, to)) if name == "whisper-cli" => build.fetch_isolated(&to, true),
            Some((build, to)) => build.fetch(&to),
            None => self.find(name).map(drop),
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

// Only remove our empty finalization directory, never unexpected entries inside it.
struct FinalSlot(PathBuf);

impl Drop for FinalSlot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

impl Download {
    /// Puts the file at `to`. Its bytes collect in a `.part` file beside it, so a download that was
    /// cut off goes on from where it stopped. They come through this process, so `curl` ends when it does.
    pub fn fetch(&self, to: &Path) -> Result<(), String> {
        Self::note(to, self.download(to))
    }

    /// A shared data file, not a program. Each writer checks its own bytes before publication:
    /// an open descriptor to a common `.part` could keep writing even after another daemon's rename.
    pub fn fetch_shared(&self, to: &Path) -> Result<(), String> {
        self.fetch_isolated(to, false)
    }

    fn fetch_isolated(&self, to: &Path, executable: bool) -> Result<(), String> {
        if to.is_file() {
            return self
                .matches_digest(to)
                .then_some(())
                .ok_or_else(|| format!("{} does not match its expected checksum", to.display()));
        }
        // Check again after parking: a peer can publish between the failure and the rename.
        let result = self
            .download_shared(to, executable)
            .or_else(|why| self.matches_digest(to).then_some(()).ok_or(why));
        if result.is_ok() {
            // A competing writer can exit after we looked for resumable bytes. Only finish
            // this download's own abandoned stages, never legacy .part files or live writers.
            for (path, id) in self.stopped(to) {
                let _ = self.finish_stage(&path, &id, None);
            }
        }
        Self::note(to, result)
    }

    fn writer_prefix(&self) -> String {
        format!("{}.part-ouro2-", self.sha256)
    }

    // A name alone cannot establish ownership: a link or a replacement must not be adopted.
    fn identity(path: &Path) -> Option<String> {
        Self::file_id(&path.symlink_metadata().ok()?)
    }

    fn file_id(meta: &std::fs::Metadata) -> Option<String> {
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (meta.nlink() == 1).then(|| format!("{}-{}", meta.dev(), meta.ino()))
        }
        #[cfg(not(unix))]
        {
            let birth = meta
                .created()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?;
            Some(birth.as_nanos().to_string())
        }
    }

    // Reserve a unique destination. Only one peer can rename a stopped stage into its own.
    // PID zero is a parked transfer with no writer, including a stopped executable download.
    fn claim(
        &self,
        path: &Path,
        pid: u32,
        expected: Option<&str>,
    ) -> std::io::Result<(tempfile::TempPath, String)> {
        let id = Self::identity(path).ok_or(std::io::ErrorKind::NotFound)?;
        if expected.is_some_and(|old| old != id) {
            return Err(std::io::ErrorKind::NotFound.into());
        }
        let stage = tempfile::Builder::new()
            .prefix(&format!("{}{pid}-{id}-", self.writer_prefix()))
            .tempfile_in(path.parent().unwrap_or(path))?
            .into_temp_path();
        std::fs::rename(path, &stage)?;
        if Self::identity(&stage).as_ref() != Some(&id) {
            // A different file landed at the source during the rename. Never consume it.
            if let Err(e) = stage.persist_noclobber(path) {
                e.path.keep().map_err(|e| e.error)?;
            }
            return Err(std::io::ErrorKind::NotFound.into());
        }
        Ok((stage, id))
    }

    fn writers(&self, to: &Path) -> impl Iterator<Item = (u32, PathBuf, String)> + use<> {
        let prefix = self.writer_prefix();
        to.parent()
            .and_then(|dir| std::fs::read_dir(dir).ok())
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(move |entry| {
                let name = entry.file_name();
                let (pid, rest) = name.to_str()?.strip_prefix(&prefix)?.split_once('-')?;
                let (id, nonce) = rest.rsplit_once('-')?;
                if nonce.is_empty() || !nonce.bytes().all(|c| c.is_ascii_alphanumeric()) {
                    return None;
                }
                let pid = pid.parse::<u32>().ok()?;
                let path = entry.path();
                (Self::identity(&path)? == id).then(|| (pid, path, id.to_owned()))
            })
    }

    fn transfer_stage(
        &self,
        to: &Path,
        (mut stage, id): (tempfile::TempPath, String),
        executable: bool,
    ) -> Result<(), String> {
        // A vacated public name may already belong to another file.
        stage.disable_cleanup(true);
        let result = self.download_to(to, Some((&stage, &id)));
        let publish = result.is_ok().then_some((to, executable));
        let finished = self.finish_stage(&stage, &id, publish);
        result.and(finished)
    }

    fn finish_stage(
        &self,
        stage: &Path,
        id: &str,
        publish: Option<(&Path, bool)>,
    ) -> Result<(), String> {
        let changed = || {
            format!(
                "{} changed during download; left it untouched",
                stage.display()
            )
        };
        if Self::identity(stage).as_deref() != Some(id) {
            return Err(changed());
        }
        let io = |e: std::io::Error| format!("could not finish {}: {e}", stage.display());
        // Keep the object open while verifying it. Until the final handoff it still
        // has its recoverable name, even if the process exits midway through hashing.
        let file = std::fs::File::open(stage).map_err(io)?;
        if Self::file_id(&file.metadata().map_err(io)?).as_deref() != Some(id) {
            return Err(changed());
        }
        if let Some((to, _)) = publish
            && !self.verify(&file).map_err(io)?
        {
            Self::finish_pinned(stage, id, &file, None)?;
            let name = to.file_name().unwrap_or_default().to_string_lossy();
            return Err(format!(
                "could not download {name}: what came is not the file it should be"
            ));
        }
        Self::finish_pinned(stage, id, &file, publish)
    }

    fn finish_pinned(
        stage: &Path,
        id: &str,
        file: &std::fs::File,
        publish: Option<(&Path, bool)>,
    ) -> Result<(), String> {
        let io = |e: std::io::Error| format!("could not finish {}: {e}", stage.display());
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let slot = FinalSlot(
            builder
                .tempdir_in(stage.parent().unwrap_or(stage))
                .map_err(io)?
                .keep(),
        );
        let mut captured = tempfile::TempPath::try_from_path(slot.0.join("bytes")).map_err(io)?;
        captured.disable_cleanup(true);
        // Capture before publishing or discarding, then compare with the pinned file.
        // Never finalize by the public name, which can now belong to another writer.
        std::fs::rename(stage, &captured).map_err(io)?;
        if Self::identity(&captured).as_deref() != Some(id)
            || Self::file_id(&file.metadata().map_err(io)?).as_deref() != Some(id)
        {
            if let Err(e) = captured.persist_noclobber(stage) {
                return Err(format!(
                    "{} changed; the other file is preserved at {}",
                    stage.display(),
                    e.path.display()
                ));
            }
            return Err(format!(
                "{} changed during download; left it untouched",
                stage.display()
            ));
        }
        captured.disable_cleanup(false);
        let Some((to, executable)) = publish else {
            return Ok(());
        };
        if executable {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o755))
                    .map_err(io)?;
            }
        }
        captured.persist_noclobber(to).map_err(|e| io(e.error))
    }

    fn stopped(&self, to: &Path) -> impl Iterator<Item = (PathBuf, String)> + use<> {
        self.writers(to).filter_map(|(pid, path, id)| {
            (!crate::turn::is_os_pid_alive(pid)).then_some((path, id))
        })
    }

    fn download_shared(&self, to: &Path, executable: bool) -> Result<(), String> {
        let dir = to.parent().unwrap_or(to);
        let name = to.file_name().unwrap_or_default().to_string_lossy();
        let io = |e: std::io::Error| format!("could not download {name}: {e}");
        std::fs::create_dir_all(dir).map_err(io)?;
        // The daemon, not curl, owns the descriptor. After a crash, one new writer can
        // claim those bytes by rename. An older CLI downloader may still own its plain .part.
        let pid = std::process::id();
        for (path, id) in self.stopped(to) {
            match self.claim(&path, pid, Some(&id)) {
                Ok(stage) => return self.transfer_stage(to, stage, executable),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io(e)),
            }
        }
        let mut seed = tempfile::NamedTempFile::new_in(dir).map_err(io)?;
        seed.disable_cleanup(true);
        let id = Self::file_id(&seed.as_file().metadata().map_err(io)?)
            .ok_or_else(|| format!("could not identify the temporary file for {name}"))?;
        let pending = self.claim(seed.path(), pid, Some(&id)).map_err(io)?;
        drop(seed);
        self.transfer_stage(to, pending, executable)
    }

    /// Keeps why the last try for `to` failed beside it, for doctor, which is another process.
    fn note(to: &Path, got: Result<(), String>) -> Result<(), String> {
        let _ = match &got {
            Ok(()) => std::fs::remove_file(why_file(to)),
            Err(why) => std::fs::write(why_file(to), why),
        };
        got
    }

    /// How getting the missing file at `to` is going.
    pub fn waiting(&self, to: &Path) -> Waiting {
        // An archive has its own name while it is unpacked.
        Self::progress(to, [self.part(to), archive(to)])
    }

    /// Follow the furthest writer, not the sum of concurrent copies of the same bytes.
    pub fn waiting_shared(&self, to: &Path) -> Waiting {
        let writers = self
            .writers(to)
            .filter_map(|(pid, path, _)| crate::turn::is_os_pid_alive(pid).then_some(path));
        Self::progress(to, writers)
    }

    fn progress(to: &Path, paths: impl IntoIterator<Item = PathBuf>) -> Waiting {
        /// Several tries' worth, so a slow or flaky connection that gets on isn't called stuck.
        /// Claude 2026-12-23; guess, not measured.
        const LATELY: Duration = Duration::from_secs(300);
        let why = (std::fs::read_to_string(why_file(to)).ok()).filter(|why| !why.is_empty());
        let here = paths
            .into_iter()
            .filter_map(|file| std::fs::metadata(file).ok())
            .filter(|file| file.len() > 0 || why.is_none())
            .filter(|file| {
                file.modified()
                    .is_ok_and(|at| at.elapsed().is_ok_and(|ago| ago < LATELY))
            })
            .max_by_key(std::fs::Metadata::len);
        match here {
            Some(file) => Waiting::Coming(file.len()),
            None => why.map_or(Waiting::NotStarted, Waiting::Failed),
        }
    }

    fn part(&self, to: &Path) -> PathBuf {
        to.with_file_name(format!("{}.part", self.sha256))
    }

    fn download(&self, to: &Path) -> Result<(), String> {
        /// Held while downloading, so whoever comes next finds the file there.
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _one = (ONE_AT_A_TIME.lock()).unwrap_or_else(PoisonError::into_inner);
        if to.is_file() {
            return Ok(());
        }
        self.download_to(to, None)
    }

    fn download_to(&self, to: &Path, pending: Option<(&Path, &str)>) -> Result<(), String> {
        let name = to.file_name().unwrap_or_default().to_string_lossy();
        let fail = |why: String| format!("could not download {name}: {why}");
        let part = pending.map_or_else(|| self.part(to), |(path, _)| path.to_path_buf());
        let check = |opened: Option<&std::fs::File>| {
            if let Some((path, id)) = pending
                && (Self::identity(path).as_deref() != Some(id)
                    || opened.is_some_and(|file| {
                        file.metadata()
                            .ok()
                            .as_ref()
                            .and_then(Self::file_id)
                            .as_deref()
                            != Some(id)
                    }))
            {
                return Err(fail("the temporary file changed; left it untouched".into()));
            }
            Ok(())
        };
        check(None)?;
        if !self.matches_digest(&part) {
            let io = |e: std::io::Error| fail(e.to_string());
            std::fs::create_dir_all(to.parent().unwrap_or(to)).map_err(io)?;
            let mut file = std::fs::File::options()
                .create(pending.is_none())
                .truncate(false)
                .write(true)
                .open(&part)
                .map_err(io)?;
            check(Some(&file))?;
            let have = file.seek(SeekFrom::End(0)).map_err(io)?;
            let mut offset = have;
            let failure = loop {
                let resumed = pending.is_some() && offset != 0;
                // A connection that brings nothing for a minute is dead: without this, curl waits on.
                let mut command = Command::new("curl");
                command
                    .args(["-fsSL", "--speed-limit", "1", "--speed-time", "60", "-C"])
                    .arg(offset.to_string())
                    .arg(&self.url);
                if resumed {
                    command.args(["--write-out", "%{stderr}\nouro-http:%{http_code}"]);
                }
                let mut curl = command
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| fail(format!("curl could not start: {e}")))?;
                let copied = match curl.stdout.take() {
                    Some(mut bytes) => std::io::copy(&mut bytes, &mut file),
                    None => Ok(0),
                };
                let out = curl.wait_with_output().map_err(io)?;
                let bytes = copied.map_err(io)?;
                check(Some(&file))?;
                if out.status.success() {
                    if offset == 0 && have != 0 {
                        file.set_len(bytes).map_err(io)?;
                    }
                    break None;
                }
                let stderr = String::from_utf8_lossy(&out.stderr);
                let (why, status) = stderr.rsplit_once("\nouro-http:").unwrap_or((&stderr, ""));
                // curl reports unsupported ranges as 33, or 22 with -f on HTTP refusal.
                // Rewind once, retaining the partial if the fresh request also brings nothing.
                if resumed
                    && bytes == 0
                    && matches!(
                        (out.status.code(), status.trim()),
                        (Some(33), _) | (Some(22), "400" | "416")
                    )
                {
                    file.rewind().map_err(io)?;
                    offset = 0;
                    continue;
                }
                break Some(why.trim().to_owned());
            };
            file.sync_all().map_err(io)?;
            drop(file);
            if let Some(why) = failure {
                if let Some((path, id)) = pending
                    && !to.is_file()
                    && part.metadata().is_ok_and(|m| m.len() > 0)
                {
                    self.claim(path, 0, Some(id))
                        .and_then(|(p, _)| p.keep().map_err(|e| e.error))
                        .map_err(io)?;
                }
                return Err(fail(why));
            }
            if pending.is_none() && !self.matches_digest(&part) {
                if to.is_file() {
                    return Ok(());
                }
                let _ = std::fs::remove_file(&part);
                return Err(fail("what came is not the file it should be".into()));
            }
        }
        check(None)?;
        if pending.is_some() {
            return Ok(());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::Permissions::from_mode(0o755);
            let _ = std::fs::set_permissions(&part, mode);
        }
        std::fs::rename(&part, to).map_err(|e| fail(e.to_string()))
    }

    /// Downloads an archive and puts the one folder in it at `to`, whole or not at all.
    fn unpack(&self, to: &Path) -> Result<(), String> {
        Self::note(to, self.download_and_unpack(to))
    }

    fn download_and_unpack(&self, to: &Path) -> Result<(), String> {
        let archive = archive(to);
        self.download(&archive)?;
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

    fn matches_digest(&self, file: &Path) -> bool {
        self.check_digest(file).is_ok_and(|matches| matches)
    }

    pub fn check_digest(&self, file: &Path) -> std::io::Result<bool> {
        self.verify(&std::fs::File::open(file)?)
    }

    fn verify(&self, mut file: &std::fs::File) -> std::io::Result<bool> {
        let mut hash = Sha256::new();
        std::io::copy(&mut file, &mut hash)?;
        Ok(format!("{:x}", hash.finalize()) == self.sha256)
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_closed_owned_stages_can_be_resumed_or_retired() {
        let dir = tempfile::tempdir().unwrap();
        let model = Download {
            url: "file:///offline".into(),
            sha256: format!("{:x}", Sha256::digest(b"complete")),
        };
        let mut writer = Command::new("true").spawn().unwrap();
        assert!(writer.wait().unwrap().success());
        let part = |pid, bytes| {
            let seed = tempfile::NamedTempFile::new_in(dir.path())
                .unwrap()
                .into_temp_path();
            std::fs::write(&seed, bytes).unwrap();
            model.claim(&seed, pid, None).unwrap().0.keep().unwrap()
        };
        let live = part(std::process::id(), "working");
        let dead = part(writer.id(), "complete");
        let replaced = part(0, "earlier attempt");
        let old = dir.path().join("preserved");
        std::fs::rename(&replaced, &old).unwrap();
        std::fs::write(&replaced, "replacement").unwrap();
        let user = dir.path().join("my model");
        std::fs::write(&user, "private").unwrap();
        let link = part(0, "link placeholder");
        std::fs::rename(&link, dir.path().join("placeholder")).unwrap();
        std::os::unix::fs::symlink(&user, &link).unwrap();
        let linked = part(0, "more than one name");
        std::fs::hard_link(&linked, dir.path().join("other link")).unwrap();
        let to = dir.path().join("model.bin");
        model.fetch_shared(&to).unwrap();
        assert_eq!(std::fs::read(to).unwrap(), b"complete");
        assert!(!dead.exists());
        assert_eq!(std::fs::read(live).unwrap(), b"working");
        assert_eq!(std::fs::read(replaced).unwrap(), b"replacement");
        assert!(link.is_symlink());
        assert!(linked.exists());
        assert_eq!(std::fs::read(user).unwrap(), b"private");
    }

    #[test]
    fn a_parked_cli_resumes_without_touching_an_old_downloaders_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote");
        // Only a range beginning after "first" can produce the expected digest.
        std::fs::write(&remote, "xxxxx second").unwrap();
        let cli = Download {
            url: format!("file://{}", remote.display()),
            sha256: format!("{:x}", Sha256::digest(b"first second")),
        };
        let to = dir.path().join("whisper-cli");
        let old = cli.part(&to);
        std::fs::write(&old, "unowned").unwrap();
        let seed = dir.path().join("seed");
        std::fs::write(&seed, "first").unwrap();
        let parked = cli.claim(&seed, 0, None).unwrap().0.keep().unwrap();
        cli.fetch_isolated(&to, true).unwrap();
        assert_eq!(std::fs::read(to).unwrap(), b"first second");
        assert_eq!(std::fs::read(old).unwrap(), b"unowned");
        assert!(!parked.exists());
    }

    #[test]
    fn a_new_occupant_after_verification_is_never_published_or_retired() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("whisper-cli");
        for (name, publish) in [("winner", Some((to.as_path(), true))), ("loser", None)] {
            let stage = dir.path().join(name);
            std::fs::write(&stage, b"checked").unwrap();
            let pinned = std::fs::File::open(&stage).unwrap();
            let id = Download::file_id(&pinned.metadata().unwrap()).unwrap();
            std::fs::rename(&stage, stage.with_extension("original")).unwrap();
            std::fs::write(&stage, b"replacement").unwrap();
            let replacement = Download::identity(&stage).unwrap();
            assert!(Download::finish_pinned(&stage, &id, &pinned, publish).is_err());
            assert!(!to.exists());
            assert_eq!(Download::identity(&stage).unwrap(), replacement);
            assert_eq!(std::fs::read(stage).unwrap(), b"replacement");
        }
    }

    #[test]
    fn a_replacement_at_a_live_name_is_neither_published_nor_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let download = Download {
            url: "file:///offline".into(),
            sha256: format!("{:x}", Sha256::digest(b"replacement")),
        };
        let seed = dir.path().join("seed");
        let to = dir.path().join("model");
        std::fs::write(&seed, "partial").unwrap();
        let stage = download.claim(&seed, std::process::id(), None).unwrap();
        let name = stage.0.to_path_buf();
        std::fs::rename(&name, &seed).unwrap();
        std::fs::write(&name, "replacement").unwrap();
        assert!(download.transfer_stage(&to, stage, false).is_err());
        assert!(!to.exists());
        assert_eq!(std::fs::read(name).unwrap(), b"replacement");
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
        assert_eq!(left(), ["node.why"]);
        assert_eq!(tools(&broken).waiting("node"), Some(Waiting::Failed(why)));

        let tools = tools(&archive);
        let part = home
            .join("tools")
            .join(format!("{}.part", tools.builds[0].1.sha256));
        // After a failed try, an empty file only says that another one began.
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
