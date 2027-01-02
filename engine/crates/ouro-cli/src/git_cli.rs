//! `ouro-v2 git status` and `git install`: which git Ouro uses, and a portable one for a Linux
//! computer that has none, such as an appliance with no package manager.
//!
//! The portable git is GitHub Desktop's dugite-native, which runs from any folder and needs only
//! libc, zlib and, for HTTPS, the computer's libcurl. It goes where v1's `ouro git install` puts
//! it, in the same form, so either program finds what the other installed:
//! `~/.ouro-cli/tools/git` is a link to the folder of the installed release.
//!
//! Everything in Ouro that needs git starts `git`. So on a computer without one, [`begin_again_with_git`]
//! starts this program again with the portable one on its `PATH`, and the daemon, the agent's
//! shell and its tool servers have it from there.

use crate::ax::{OutcomeBuilder, Postcondition, TOOL_NAME, next_step};
use crate::updater::{HttpsReleaseTransport, ReleaseTransport, extract_tar_gz};
use crate::{ExecResult, Parsed, cli_version, failure, has, refused, user_home_dir};
use ouro_core::exec::OutputOnceEnded;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

const RELEASE: &str = "v2.56.0-2";
const BUILD: &str = "v2.56.0-a44aeca";
/// What says which release a folder holds. v1 reads and writes it too.
const MARKER: &str = "ouro-portable-git.json";
/// 128 MiB: Copilot 2027-01-02, five times the archive of this release, to end a download that
/// never stops; derived.
const MAX_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;

struct Asset {
    name: String,
    sha256: &'static str,
}

/// The build for a computer, by the names [`std::env::consts`] gives its system and processor.
fn asset(os: &str, arch: &str) -> Option<Asset> {
    let (arch, sha256) = match (os, arch) {
        ("linux", "aarch64") => (
            "arm64",
            "d5ce120515bf3013a014e6a918aa87ec0f7a6f5f9687c48d50127e637cb9b6c2",
        ),
        ("linux", "x86_64") => (
            "x64",
            "1efd8ce0516b670b6b6d0f49ecaf395ceb8cf7fff3f5857259763d97a1238df9",
        ),
        ("linux", "arm") => (
            "arm",
            "7a14edae189f791e64f8d037c8e3830acd648cd1ad891db40c8d6469d33b36cd",
        ),
        _ => return None,
    };
    let name = format!("dugite-native-{BUILD}-ubuntu-{arch}.tar.gz");
    Some(Asset { name, sha256 })
}

fn here() -> Option<Asset> {
    asset(std::env::consts::OS, std::env::consts::ARCH)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Marker {
    release: String,
    #[serde(default)]
    asset: String,
    #[serde(default)]
    sha256: String,
    git_version: String,
    #[serde(default)]
    installed_at: String,
}

fn marker(folder: &Path) -> Option<Marker> {
    serde_json::from_slice(&std::fs::read(folder.join(MARKER)).ok()?).ok()
}

fn root(home: &Path) -> PathBuf {
    home.join(".ouro-cli/tools/git")
}

fn runs(program: &Path) -> bool {
    #[cfg(unix)]
    let executable = |m: &std::fs::Metadata| {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = |_: &std::fs::Metadata| true;
    std::fs::metadata(program).is_ok_and(|m| m.is_file() && executable(&m))
}

/// The first git on `path` that isn't in the folder `but`.
fn on_path(path: &OsStr, but: &Path) -> Option<PathBuf> {
    let name = format!("git{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty() && dir != but)
        .map(|dir| dir.join(&name))
        .find(|git| runs(git))
}

/// What a dugite git needs to find its helpers, templates and certificates from any folder. Its
/// own wrapper also sets `PREFIX`, which npm reads too, so that stays out.
fn needs(root: &Path) -> Vec<(&'static str, PathBuf)> {
    let mut set = vec![
        ("GIT_EXEC_PATH", root.join("libexec/git-core")),
        ("GIT_TEMPLATE_DIR", root.join("share/git-core/templates")),
    ];
    let certificates = root.join("ssl/cacert.pem");
    if certificates.exists() {
        set.push(("GIT_SSL_CAINFO", certificates));
    }
    set
}

/// Where this computer has no git and the portable one is installed, starts this program again in
/// this same process with that one on its `PATH`. Once the computer has a git of its own, a program
/// started by such a one drops it again the same way: that git can't use the portable one's parts.
/// Returns when there is nothing to do or it can't.
#[cfg(target_os = "linux")]
pub fn begin_again_with_git() {
    use std::os::unix::process::CommandExt;
    let (Some(home), Some(path)) = (user_home_dir(), std::env::var_os("PATH")) else {
        return;
    };
    let root = root(&home);
    let bin = root.join("bin");
    let wanted = runs(&bin.join("git")) && on_path(&path, &bin).is_none();
    // So the second time there is nothing to do, and this never goes round.
    if std::env::split_paths(&path).any(|dir| dir == bin) == wanted {
        return;
    }
    // First, so that what runs when a git is installed goes on with the one it has parts for.
    let ours = wanted.then(|| bin.clone());
    let others = std::env::split_paths(&path).filter(|dir| *dir != bin);
    let path = std::env::join_paths(ours.into_iter().chain(others));
    let (Ok(path), Ok(program)) = (path, std::env::current_exe()) else {
        return;
    };
    let mut args = std::env::args_os();
    let mut again = Command::new(program);
    again.arg0(args.next().unwrap_or_else(|| TOOL_NAME.into()));
    again.args(args).env("PATH", path);
    for (name, value) in needs(&root) {
        match std::env::var_os(name) {
            None if wanted => again.env(name, value),
            Some(set) if !wanted && set == value => again.env_remove(name),
            _ => continue,
        };
    }
    // It only returns when it failed, and then what needs git says that there is none.
    let _ = again.exec();
}

/// `git install`, with what it takes from this computer and the network.
struct Install<'a> {
    asset: &'a Asset,
    home: &'a Path,
    from: &'a dyn ReleaseTransport,
}

fn said(what: &str, why: impl std::fmt::Display) -> String {
    format!("{what}: {why}")
}

impl Install<'_> {
    /// Whether it was brought now, or was here, and what it is. The archive must be the pinned
    /// one, and the git in it must run here, before it takes the place of anything.
    fn run(&self, force: bool) -> Result<(bool, Marker), String> {
        let root = root(self.home);
        let tools = root.parent().unwrap_or(self.home);
        let folder = format!("git-{RELEASE}");
        let io = |e: io::Error| said(&format!("could not write in {}", tools.display()), e);
        std::fs::create_dir_all(tools).map_err(io)?;
        // Held until this ends, so two of them don't take each other's folder away.
        let lock = std::fs::File::create(tools.join(".git-install.lock")).map_err(io)?;
        lock.lock().map_err(io)?;
        let points_at = match std::fs::read_link(&root) {
            Ok(to) => Some(to),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => {
                return Err(format!(
                    "{} is there and isn't the link to a portable git",
                    root.display()
                ));
            }
        };
        let target = tools.join(&folder);
        if !force
            && points_at.as_deref() == Some(Path::new(&folder))
            && runs(&target.join("bin/git"))
            && let Some(installed) = marker(&target).filter(|m| m.release == RELEASE)
        {
            return Ok((false, installed));
        }

        // Whatever stops this, what it made so far goes.
        let partial = (tempfile::Builder::new().prefix(".git-").suffix(".partial"))
            .tempdir_in(tools)
            .map_err(io)?;
        let made = partial.path().join("git");
        std::fs::create_dir(&made).map_err(io)?;
        let archive = partial.path().join("git.tar.gz");
        let url = format!(
            "https://github.com/desktop/dugite-native/releases/download/{RELEASE}/{}",
            self.asset.name
        );
        let bytes = self.from.get_bytes(&url, MAX_ARCHIVE_BYTES)?;
        let sum = format!("{:x}", Sha256::digest(&bytes));
        if sum != self.asset.sha256 {
            return Err(format!(
                "what came from {url} isn't the file it should be: its SHA-256 is {sum}, not {}",
                self.asset.sha256
            ));
        }
        std::fs::write(&archive, bytes).map_err(io)?;
        extract_tar_gz(&archive, &made)?;
        let installed = Marker {
            release: RELEASE.into(),
            asset: self.asset.name.clone(),
            sha256: sum,
            git_version: works(&made)?,
            installed_at: ouro_arc::format_iso8601_utc(ouro_core::Clock::now_ms(
                &ouro_core::SystemClock,
            )),
        };
        let text = serde_json::to_string_pretty(&installed).map_err(|e| e.to_string())?;
        std::fs::write(made.join(MARKER), text + "\n").map_err(io)?;

        if target.symlink_metadata().is_ok() {
            std::fs::rename(&target, partial.path().join("previous")).map_err(io)?;
        }
        std::fs::rename(&made, &target).map_err(io)?;
        let link = partial.path().join("link");
        link_folder(Path::new(&folder), &link).map_err(io)?;
        std::fs::rename(&link, &root).map_err(io)?;
        forget_others(tools, &[&target, partial.path()]);
        Ok((true, installed))
    }
}

#[cfg(unix)]
fn link_folder(to: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(to, link)
}

#[cfg(windows)]
fn link_folder(to: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_dir(to, link)
}

/// The version of the git in `folder`, or why it is no use on this computer.
fn works(folder: &Path) -> Result<String, String> {
    let git = folder.join("bin/git");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    let no_start = |e: io::Error| said("the portable git doesn't run on this computer", e);
    let version = (Command::new(&git).arg("--version").output_once_ended()).map_err(no_start)?;
    if !version.status.success() {
        let why = text(&version.stderr);
        return Err(said("the portable git doesn't run on this computer", why));
    }
    // As a sync starts it. Given no address, the part that speaks HTTPS prints how it is used.
    // Without libcurl it doesn't get that far.
    let https = (Command::new(&git).arg("remote-https").envs(needs(folder)))
        .output_once_ended()
        .map_err(no_start)?;
    let why = text(&https.stderr);
    if why.contains("is not a git command") {
        return Err(said("the portable git doesn't find its own parts", why));
    }
    if https.status.code() == Some(127) || why.contains("error while loading shared libraries") {
        let why = (why.lines().find(|line| line.contains("shared librar"))).unwrap_or(&why);
        return Err(format!(
            "the portable git can't use HTTPS on this computer, which needs libcurl \
             (libcurl.so.4): {why}"
        ));
    }
    Ok(text(&version.stdout))
}

/// Removes the releases before this one, and what an install that was cut off left. Only what an
/// install makes has these names.
fn forget_others(tools: &Path, keep: &[&Path]) {
    for entry in std::fs::read_dir(tools).into_iter().flatten().flatten() {
        let (path, name) = (entry.path(), entry.file_name());
        let name = name.to_string_lossy();
        let cut_off = name.ends_with(".partial") || name.ends_with(".tar.gz");
        let ours = name.starts_with("git-v") || (name.starts_with(".git-") && cut_off);
        if !ours || keep.contains(&path.as_path()) {
            continue;
        }
        // A link isn't followed. What can't go now goes with the next install.
        let _ = match entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            true => std::fs::remove_dir_all(&path),
            false => std::fs::remove_file(&path),
        };
    }
}

/// Which git there is, for `git status`.
struct Found {
    /// The computer's own.
    system: Option<PathBuf>,
    portable: Option<(PathBuf, Option<Marker>)>,
}

impl Found {
    fn of(home: Option<&Path>, path: &OsStr) -> Self {
        let root = home.map(root);
        let bin = root.as_deref().map(|root| root.join("bin"));
        let installed = root.filter(|root| runs(&root.join("bin/git")));
        Self {
            system: on_path(path, &bin.unwrap_or_default()),
            portable: installed.map(|root| {
                let marker = marker(&root);
                (root, marker)
            }),
        }
    }

    /// As v1 says it.
    fn says(&self, can_install: bool) -> String {
        let system = self.system.as_ref();
        let mut lines = vec![match system {
            Some(git) => format!("system git: {}", git.display()),
            None => "system git: none".into(),
        }];
        if let Some((root, marker)) = &self.portable {
            let what = marker.as_ref();
            let what = what.map(|m| format!(" ({}, {})", m.git_version, m.release));
            lines.push(format!(
                "portable git: {}{}",
                root.display(),
                what.unwrap_or_default()
            ));
        }
        lines.push(match (system, &self.portable) {
            (Some(_), _) => "in use: system git".into(),
            (None, Some(_)) => "in use: portable git".into(),
            (None, None) if can_install => format!("in use: none; run `{TOOL_NAME} git install`"),
            (None, None) => format!("in use: none; {}", by_hand(std::env::consts::OS)),
        });
        lines.join("\n")
    }
}

/// How git gets on a computer there is no portable one for.
fn by_hand(os: &str) -> &'static str {
    if os == "macos" {
        "install Apple's command line tools with `xcode-select --install`, which asks on the Mac's screen"
    } else {
        "install git with the host's package manager"
    }
}

pub(crate) fn status() -> ExecResult {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = Found::of(user_home_dir().as_deref(), &path);
    let text = found.says(here().is_some());
    let in_use = match (&found.system, &found.portable) {
        (Some(_), _) => Some("system"),
        (None, Some(_)) => Some("portable"),
        (None, None) => None,
    };
    let mut out = OutcomeBuilder::done("git status", &text);
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "looked for git on the PATH and in Ouro's own tools".into(),
    };
    if in_use.is_none() && here().is_some() {
        out.next = vec![next_step(
            format!("{TOOL_NAME} git install"),
            "brings a portable git",
        )];
    }
    out.data = Some(json!({
        "in_use": in_use,
        "system": found.system,
        "portable": found.portable.map(|(root, marker)| json!({
            "path": root,
            "version": marker.as_ref().map(|m| &m.git_version),
            "release": marker.as_ref().map(|m| &m.release),
        })),
        "can_install": here().is_some(),
    }));
    ExecResult::Outcome {
        outcome: Box::new(out),
        text,
    }
}

pub(crate) fn install(p: &Parsed) -> ExecResult {
    let stop = |code, problem, fix: &str| {
        refused(Box::new(failure("git install", code, problem, fix.into())))
    };
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let Some(asset) = asset(os, arch) else {
        let problem = format!("there is no portable git for {os} on {arch}");
        return stop("no_portable_git", problem, by_hand(os));
    };
    let Some(home) = user_home_dir() else {
        let problem = "this account has no home folder to keep it in".into();
        return stop("no_home", problem, "set HOME and run it again");
    };
    let install = Install {
        asset: &asset,
        home: &home,
        from: &HttpsReleaseTransport::new(cli_version()),
    };
    let (new, git) = match install.run(has(p, "force")) {
        Ok(installed) => installed,
        Err(why) => {
            let fix = format!(
                "clear what that names and run `{TOOL_NAME} git install` again, or {}",
                by_hand(os)
            );
            return stop("git_install_failed", why, &fix);
        }
    };
    let (root, version) = (root(&home), &git.git_version);
    let text = if new {
        format!(
            "installed {version} at {}\n\
             Ouro uses it whenever this host has no git of its own. An agent that runs now uses it \
             once it is started again with `{TOOL_NAME} restart`.",
            root.display()
        )
    } else {
        format!(
            "portable git is already installed: {version} at {}",
            root.display()
        )
    };
    let mut out = OutcomeBuilder::done("git install", &text);
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: if new {
            "checked the archive's SHA-256, then ran the git in it".into()
        } else {
            "read which release is installed".into()
        },
    };
    out.data = Some(json!({
        "installed": new,
        "path": root,
        "version": version,
        "release": git.release,
    }));
    ExecResult::Outcome {
        outcome: Box::new(out),
        text,
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// Answers each download with the same bytes.
    struct Sends(Vec<u8>);

    impl ReleaseTransport for Sends {
        fn get_json(&self, _: &str) -> Result<Value, String> {
            Err("not asked for".into())
        }
        fn get_bytes(&self, url: &str, _: usize) -> Result<Vec<u8>, String> {
            assert!(url.starts_with("https://github.com/desktop/dugite-native/"));
            Ok(self.0.clone())
        }
    }

    /// An archive laid out as dugite's is, with `script` for its git.
    fn archive(script: &str) -> Vec<u8> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join("bin/git");
        std::fs::create_dir_all(dir.path().join("libexec/git-core")).unwrap();
        std::fs::create_dir_all(dir.path().join("ssl")).unwrap();
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        std::fs::write(dir.path().join("ssl/cacert.pem"), "").unwrap();
        std::fs::write(&git, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let to = tempfile::tempdir().unwrap();
        let to = to.path().join("made.tar.gz");
        let packed = Command::new("tar")
            .arg("-czf")
            .args([&to, Path::new("-C"), dir.path()])
            .arg(".")
            .output_once_ended()
            .unwrap();
        assert!(packed.status.success(), "{packed:?}");
        std::fs::read(to).unwrap()
    }

    /// Installs what has `script` for its git, under `home`.
    fn install(home: &Path, script: &str, force: bool) -> Result<(bool, Marker), String> {
        let bytes = archive(script);
        let sum: &'static str = format!("{:x}", Sha256::digest(&bytes)).leak();
        let asset = Asset {
            name: "made-up.tar.gz".into(),
            sha256: sum,
        };
        Install {
            asset: &asset,
            home,
            from: &Sends(bytes),
        }
        .run(force)
    }

    fn git(version: &str) -> String {
        format!("[ \"$1\" = --version ] && echo 'git version {version}' || exit 129")
    }

    fn names(tools: &Path) -> Vec<String> {
        let mut names: Vec<_> = (std::fs::read_dir(tools).unwrap())
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn it_is_installed_once_and_again_only_when_asked() {
        let home = tempfile::tempdir().unwrap();
        let root = root(home.path());
        let tools = root.parent().unwrap();
        // v1 left these: an older release, and a download that was cut off.
        std::fs::create_dir_all(tools.join("git-v2.1.0-1/bin")).unwrap();
        std::fs::create_dir_all(tools.join(".git-v2.1.0-1.partial")).unwrap();
        std::fs::write(tools.join(".git-v2.1.0-1.tar.gz"), "").unwrap();
        std::fs::create_dir(tools.join("node")).unwrap();
        link_folder(Path::new("git-v2.1.0-1"), &root).unwrap();

        let (new, made) = install(home.path(), &git("9.1"), false).unwrap();
        assert!(new);
        assert_eq!(made.git_version, "git version 9.1");
        let folder = format!("git-{RELEASE}");
        assert_eq!(std::fs::read_link(&root).unwrap(), Path::new(&folder));
        let there = [".git-install.lock", "git", &folder, "node"];
        assert_eq!(names(tools), there);
        // v1 reads the same note.
        let note: Value =
            serde_json::from_slice(&std::fs::read(root.join(MARKER)).unwrap()).unwrap();
        assert_eq!(note["release"], RELEASE);
        assert_eq!(note["gitVersion"], "git version 9.1");

        let (new, same) = install(home.path(), &git("9.2"), false).unwrap();
        assert!(!new);
        assert_eq!(same, made);
        let (new, other) = install(home.path(), &git("9.2"), true).unwrap();
        assert!(new);
        assert_eq!(other.git_version, "git version 9.2");
        assert_eq!(marker(&root), Some(other));
        assert_eq!(names(tools), there);
    }

    #[test]
    fn what_is_no_use_here_takes_the_place_of_nothing() {
        let home = tempfile::tempdir().unwrap();
        let root = root(home.path());
        let tools = root.parent().unwrap();
        install(home.path(), &git("9.1"), false).unwrap();
        let before = names(tools);
        let no_curl = "[ \"$1\" = --version ] || { echo 'git-remote-https: error while loading \
                       shared libraries: libcurl.so.4: cannot open' >&2; exit 127; }";
        let no_parts = "[ \"$1\" = --version ] || { echo \"git: 'remote-https' is not a git \
                        command\" >&2; exit 1; }";
        for (script, says) in [
            ("echo 'wrong kind' >&2; exit 126", "wrong kind"),
            (no_curl, "libcurl.so.4"),
            (no_parts, "its own parts"),
        ] {
            let why = install(home.path(), script, true).unwrap_err();
            assert!(why.contains(says), "{why}");
            assert_eq!(marker(&root).unwrap().git_version, "git version 9.1");
            assert_eq!(names(tools), before);
        }

        let wrong = Install {
            asset: &here().unwrap_or(Asset {
                name: "made-up.tar.gz".into(),
                sha256: "0",
            }),
            home: home.path(),
            from: &Sends(archive(&git("9.3"))),
        };
        let why = wrong.run(true).unwrap_err();
        assert!(why.contains("SHA-256"), "{why}");
        assert_eq!(names(tools), before);

        std::fs::remove_file(&root).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("mine"), "").unwrap();
        let why = install(home.path(), &git("9.3"), true).unwrap_err();
        assert!(why.contains("isn't the link"), "{why}");
        assert!(root.join("mine").exists());
    }

    #[test]
    fn status_tells_the_computers_git_from_the_portable_one() {
        let home = tempfile::tempdir().unwrap();
        let (home, root) = (home.path(), root(home.path()));
        let nothing = Found::of(Some(home), OsStr::new("/nowhere"));
        let none = format!("system git: none\nin use: none; run `{TOOL_NAME} git install`");
        assert_eq!(nothing.says(true), none);
        assert!(nothing.says(false).contains("in use: none; install"));

        install(home, &git("9.1"), false).unwrap();
        let shown = format!(
            "portable git: {} (git version 9.1, {RELEASE})",
            root.display()
        );
        // As it is once this program has started itself again.
        let path = std::env::join_paths([Path::new("/nowhere"), &root.join("bin")]).unwrap();
        let portable = Found::of(Some(home), &path);
        let says = format!("system git: none\n{shown}\nin use: portable git");
        assert_eq!(portable.says(true), says);

        let own = root.join("libexec");
        std::os::unix::fs::symlink(root.join("bin/git"), own.join("git")).unwrap();
        let path = std::env::join_paths([&root.join("bin"), &own]).unwrap();
        let says = format!(
            "system git: {}\n{shown}\nin use: system git",
            own.join("git").display()
        );
        assert_eq!(Found::of(Some(home), &path).says(true), says);
    }
}
