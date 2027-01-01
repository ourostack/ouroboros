//! Linux needs both programs from a recent FFmpeg build to read a tiled iPhone photo.

use super::{Ffmpeg, os, run, scratch};
use ouro_core::tools::{self, Download, Tools, Waiting};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) struct Linux {
    dirs: Vec<PathBuf>,
    install: Option<(Download, PathBuf)>,
}

// Static LGPL builds linked from ffmpeg.org/download.html. Pin a month-end release
// (kept for two years), not a daily build or the moving "latest" tag.
pub(super) fn build() -> Option<(Download, PathBuf)> {
    let (target, sha256) = match (std::env::consts::ARCH, cfg!(target_env = "gnu")) {
        ("x86_64", true) => (
            "linux64",
            "bf268ec74d429d326b1aabcce78012d463f383ada0a2d1c438f9343a753cb1d6",
        ),
        ("aarch64", true) => (
            "linuxarm64",
            "73e935cda863b75a3b6d7ff9e4ce69c6a07620de345f6bca4d4a1052ae011f34",
        ),
        _ => return None,
    };
    let release = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45";
    let url = format!("{release}/ffmpeg-n9.1-7-gb19b76de55-{target}-lgpl-9.1.tar.xz");
    let to = tools::folder()?.join(format!("ffmpeg-{target}-b19b76de55"));
    Some((
        Download {
            url,
            sha256: sha256.into(),
        },
        to,
    ))
}

impl Linux {
    pub(super) fn here() -> Self {
        Self {
            dirs: Tools::of_this_computer().dirs,
            install: build(),
        }
    }

    pub(super) fn find(&self) -> Result<Ffmpeg, String> {
        let mut why = None;
        let managed = self.install.as_ref().map(|(_, to)| to.join("bin"));
        let mut seen = std::collections::HashSet::new();
        for dir in self.dirs.iter().chain(managed.iter()) {
            if !dir.is_absolute() || !seen.insert(dir) || !dir.join("ffmpeg").is_file() {
                continue;
            }
            match pair(dir) {
                Ok(found) => return Ok(found),
                Err(reason) => {
                    why.get_or_insert(reason);
                }
            }
        }
        let why = why.as_deref().unwrap_or("ffmpeg is not installed");
        Err(format!(
            "iPhone photos need ffmpeg and ffprobe 7.1 or later; {why}"
        ))
    }

    pub(super) fn missing(&self) -> Option<(String, Option<Waiting>)> {
        let why = self.find().err()?;
        let state = self.install.as_ref().map(|(build, to)| build.waiting(to));
        Some((why, state))
    }

    pub(super) fn get(&self) -> Result<(), String> {
        let Some((build, to)) = &self.install else {
            return self.find().map(drop);
        };
        // The startup check, a waiting photo and other agents can all ask at once.
        let lock = std::fs::create_dir_all(to.parent().unwrap_or(to))
            .and_then(|()| lock_file(to))
            .and_then(|lock| {
                lock.lock()?;
                Ok(lock)
            })
            .map_err(|e| format!("cannot prepare {}: {e}", to.display()));
        let _lock = match lock {
            Ok(lock) => lock,
            Err(why) => return build.note(to, Err(why)),
        };
        if self.find().is_ok() {
            return Ok(());
        }
        build.unpack_checked(to, |dir| pair(&dir.join("bin")).map(drop))
    }

    /// Removes an unfinished download. Another agent that is at one holds the lock, and keeps it.
    pub(super) fn clear(&self) {
        let Some((build, to)) = &self.install else {
            return;
        };
        if build.left_over(to)
            && let Ok(lock) = lock_file(to)
            && lock.try_lock().is_ok()
        {
            build.clear(to);
        }
    }
}

fn lock_file(to: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(to.with_extension("lock"))
}

fn pair(dir: &Path) -> Result<Ffmpeg, String> {
    let work = scratch()?;
    let check = |name: &str| {
        let path = dir.join(name);
        if !path.is_file() {
            return Err(format!("{name} is missing from {}", dir.display()));
        }
        // Copilot, 2026-12-27: allow a cold shared-library load but bound a stuck
        // version probe in doctor and the daemon. Estimate, not measured.
        let timeout = Duration::from_secs(2);
        let out = run(&path, &os(&["-version"]), timeout, work.path()).map_err(|e| e.0)?;
        let version = out
            .strip_prefix(&format!("{name} version "))
            .and_then(|rest| rest.split_whitespace().next())
            .ok_or_else(|| format!("{name} did not report its version"))?;
        let parsed = version
            .strip_prefix('n')
            .unwrap_or(version)
            .split_once('.')
            .and_then(|(major, rest)| {
                let minor = rest.split(|c: char| !c.is_ascii_digit()).next()?;
                Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
            });
        // The synthetic tiles in #3930 worked on 7.1 and later, not Ubuntu 24.04's 6.1.
        if parsed.is_some_and(|v| v >= (7, 1)) {
            Ok(path)
        } else {
            Err(format!("found {name} {version}"))
        }
    };
    Ok(Ffmpeg::new(check("ffmpeg")?, check("ffprobe")?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::process::Command;

    fn program(dir: &Path, name: &str, version: &str) {
        std::fs::create_dir_all(dir).unwrap();
        // Close the writer in a child before any other test can inherit it (ETXTBSY).
        assert!(
            Command::new("/bin/sh")
                .arg("-c")
                .arg(r#"printf '#!/bin/sh\n[ "$1" = -version ] || exit 1\necho "%s version %s"\n' "$2" "$3" > "$1" && chmod +x "$1""#)
                .arg("sh")
                .arg(dir.join(name))
                .args([name, version])
                .status()
                .unwrap()
                .success()
        );
    }

    /// Makes `file` look an hour old.
    fn age(file: &Path) {
        let then = std::time::SystemTime::now() - Duration::from_secs(3600);
        let file = std::fs::File::options().write(true).open(file).unwrap();
        file.set_modified(then).unwrap();
    }

    fn fixture(home: &Path, version: &str) -> Linux {
        let bin = home.join("release/bin");
        program(&bin, "ffmpeg", "n9.1-7-gb19b76de55-20261130");
        program(&bin, "ffprobe", version);
        let archive = home.join(format!("pair-{version}.tar.xz"));
        assert!(
            Command::new("tar")
                .arg("-cJf")
                .arg(&archive)
                .arg("-C")
                .arg(home)
                .arg("release")
                .status()
                .unwrap()
                .success()
        );
        let download = Download {
            url: format!("file://{}", archive.display()),
            sha256: format!("{:x}", Sha256::digest(std::fs::read(archive).unwrap())),
        };
        Linux {
            dirs: vec![home.join("system")],
            install: Some((download, home.join("tools/pair"))),
        }
    }

    #[test]
    fn linux_photos_get_a_checked_pair_when_either_program_is_missing_or_old() {
        let home = tempfile::tempdir().unwrap();
        let linux = fixture(home.path(), "n9.1-7-gb19b76de55-20261130");
        let system = &linux.dirs[0];
        assert!(linux.find().is_err());
        program(system, "ffmpeg", "6.1.1-3ubuntu5");
        program(system, "ffprobe", "6.1.1-3ubuntu5");
        let (why, state) = linux.missing().unwrap();
        assert!(
            why.contains("6.1.1") && why.contains("7.1") && why.contains("iPhone photos"),
            "{why}"
        );
        assert_eq!(state, Some(Waiting::NotStarted));

        linux.get().unwrap();
        let pair = linux.find().unwrap();
        assert_eq!(pair.ffmpeg, home.path().join("tools/pair/bin/ffmpeg"));
        assert_eq!(pair.ffprobe, home.path().join("tools/pair/bin/ffprobe"));
        assert!(linux.missing().is_none());
        assert!(
            std::fs::read_to_string(system.join("ffmpeg"))
                .unwrap()
                .contains("6.1.1")
        );

        program(system, "ffmpeg", "8.0.1");
        assert_eq!(
            linux.find().unwrap().ffmpeg,
            pair.ffmpeg,
            "ffprobe is still old"
        );
        program(system, "ffprobe", "7.1.6-1");
        let installed = linux.find().unwrap();
        assert_eq!(installed.ffmpeg, system.join("ffmpeg"));
        assert_eq!(installed.ffprobe, system.join("ffprobe"));
    }

    #[test]
    fn linux_photos_recover_on_a_machine_without_either_program() {
        let home = tempfile::tempdir().unwrap();
        let mut linux = fixture(home.path(), "9.1");
        let build = &mut linux.install.as_mut().unwrap().0;
        let url = std::mem::replace(
            &mut build.url,
            format!("file://{}/missing.tar.xz", home.path().display()),
        );
        let why = linux.get().unwrap_err();
        assert!(why.contains("could not download"));
        assert_eq!(linux.missing().unwrap().1, Some(Waiting::Failed(why)));
        linux.install.as_mut().unwrap().0.url = url;
        linux.get().unwrap();
        assert!(linux.missing().is_none());
        assert!(!home.path().join("tools/pair.why").exists());
    }

    #[test]
    fn linux_photos_repair_a_damaged_managed_pair_after_checking_the_replacement() {
        let home = tempfile::tempdir().unwrap();
        let linux = fixture(home.path(), "9.1");
        linux.get().unwrap();
        let pair = linux.find().unwrap();
        std::fs::rename(&pair.ffprobe, home.path().join("moved")).unwrap();
        let broken = fixture(home.path(), "6.1.1");
        assert!(broken.get().unwrap_err().contains("ffprobe 6.1.1"));
        assert!(pair.ffmpeg.is_file());
        linux.get().unwrap();
        assert_eq!(linux.find().unwrap().ffprobe, pair.ffprobe);
        assert!(linux.missing().is_none());
    }

    #[test]
    fn linux_photos_report_a_blocked_setup_lock_before_downloading() {
        let home = tempfile::tempdir().unwrap();
        let linux = fixture(home.path(), "9.1");
        std::fs::create_dir_all(home.path().join("tools/pair.lock")).unwrap();
        let why = linux.get().unwrap_err();
        assert!(why.contains("cannot prepare"), "{why}");
        assert_eq!(linux.missing().unwrap().1, Some(Waiting::Failed(why)));
    }

    #[test]
    fn linux_photos_never_publish_a_checked_archive_with_an_unusable_probe() {
        let home = tempfile::tempdir().unwrap();
        let linux = fixture(home.path(), "6.1.1");
        let why = linux.get().unwrap_err();
        assert!(why.contains("ffprobe 6.1.1"), "{why}");
        assert!(!home.path().join("tools/pair").exists());
        std::fs::remove_file(home.path().join("pair-6.1.1.tar.xz")).unwrap();
        assert_eq!(linux.get().unwrap_err(), why);
        assert_eq!(linux.missing().unwrap().1, Some(Waiting::Failed(why)));
    }

    #[test]
    fn linux_photos_keep_no_archive_after_a_failed_setup_and_use_one_an_older_build_kept() {
        let home = tempfile::tempdir().unwrap();
        let linux = fixture(home.path(), "9.1");
        let (build, to) = linux.install.as_ref().unwrap();
        let failed = || {
            build
                .unpack_checked(to, |_| Err("cannot start ffprobe".into()))
                .unwrap_err()
        };
        failed();
        age(&to.with_extension("tar.xz"));
        let why = failed();
        assert_eq!(
            linux.missing().unwrap().1,
            Some(Waiting::Failed(why.clone()))
        );
        assert!(!to.with_extension("tar.xz").exists());
        // Gone from where it comes from, so a download would fail in other words.
        std::fs::remove_file(home.path().join("pair-9.1.tar.xz")).unwrap();
        assert_eq!(linux.get().unwrap_err(), why);

        let linux = fixture(home.path(), "9.2");
        let (_, to) = linux.install.as_ref().unwrap();
        let source = home.path().join("pair-9.2.tar.xz");
        std::fs::rename(&source, to.with_extension("tar.xz")).unwrap();
        linux.get().unwrap();
        assert!(linux.find().is_ok());
        assert!(!to.with_extension("tar.xz").exists());
        assert!(!to.with_extension("why").exists());
    }

    #[test]
    fn linux_photos_leftovers_go_unless_another_agent_is_setting_them_up() {
        let home = tempfile::tempdir().unwrap();
        let linux = fixture(home.path(), "9.1");
        let (_, to) = linux.install.as_ref().unwrap();
        linux.clear();
        assert!(
            !to.parent().unwrap().exists(),
            "nothing to do writes nothing"
        );
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        let (archive, why) = (to.with_extension("tar.xz"), to.with_extension("why"));
        std::fs::write(&archive, "bytes").unwrap();
        std::fs::write(&why, "could not unpack").unwrap();
        age(&archive);
        let other = lock_file(to).unwrap();
        other.lock().unwrap();
        linux.clear();
        assert!(archive.exists() && why.exists());
        drop(other);
        linux.clear();
        assert!(!archive.exists() && !why.exists());
    }

    #[test]
    fn linux_photos_skip_bad_candidates_and_never_install_unverified_bytes() {
        let home = tempfile::tempdir().unwrap();
        let mut linux = fixture(home.path(), "9.1");
        linux.install.as_mut().unwrap().0.sha256 = "0".repeat(64);
        let why = linux.get().unwrap_err();
        assert!(why.contains("not the file"), "{why}");
        assert!(!home.path().join("tools/pair").exists());
        assert_eq!(linux.missing().unwrap().1, Some(Waiting::Failed(why)));
        let system = &linux.dirs[0];
        program(system, "ffmpeg", "7.1");
        assert!(linux.find().unwrap_err().contains("ffprobe is missing"));
        program(system, "ffprobe", "unknown");
        assert!(linux.find().is_err());
        let other = home.path().join("other");
        program(&other, "ffmpeg", "7.1");
        program(&other, "ffprobe", "7.1");
        linux.dirs.push(other.clone());
        linux.get().unwrap();
        assert_eq!(linux.find().unwrap().ffprobe, other.join("ffprobe"));
        assert!(linux.missing().is_none());
    }
}
