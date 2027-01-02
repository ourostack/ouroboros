//! The build before the installed one, and `ouro-v2 rollback`, which goes back to it.
//!
//! Every install that replaces a build keeps it in [`folder`], inside the install's own folder, so
//! two installs on one machine never mix. Going back to an older build, with `rollback` or with
//! `update --version`, also leaves a [`Hold`] there: the hourly job ([`crate::auto_update`])
//! installs nothing until it runs out. The next build someone installs ends it, because each
//! install starts the folder afresh.

use crate::ax::{AxRef, OutcomeBuilder, Postcondition};
use crate::bad_release::{self, BadRelease};
use crate::{ExecResult, TOOL_NAME, failure, updater};
use ouro_core::{Clock, SystemClock};
use ouro_daemon::installation::Record;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

// 7 days: v1's `ouro rollback` pin (PIN_MAX_AGE_MS in src/heart/versioning/self-update.ts), so one
// rule covers both programs; carried over 2026-12-24 for #3238, not measured.
const HOLD_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const HOLD_FILE: &str = "hold.json";
/// The hold an install ended, which comes back with the build it replaced.
const HOLD_BEFORE: &str = "hold-before.json";
/// In every build that waits for a [`Hold`]. The installed build runs the hourly job, and one from
/// before holds would install the newer release again.
static WAITS: &[u8] = b"\x1eouro-v2-waits-for-hold\x1e";

/// Someone went back to an older build, so updates wait.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Hold {
    /// The build that was replaced.
    pub from: String,
    pub until_ms: u64,
    /// The release marked bad that someone installed by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named: Option<String>,
}

impl Hold {
    /// What it means for the reader, and how to end it.
    pub fn says(&self, tool: &str) -> String {
        format!(
            "automatic updates wait until {}; `{tool} update` installs the newest release now",
            ouro_arc::format_iso8601_utc(self.until_ms)
        )
    }

    /// The same, with the reason first.
    pub fn why(&self, tool: &str) -> String {
        if let Some(tag) = &self.named {
            return format!(
                "{tag} is marked bad and was installed by name, so {}",
                self.says(tool)
            );
        }
        format!(
            "{} was replaced by an earlier build by hand, so {}",
            self.from,
            self.says(tool)
        )
    }
}

/// Where an install keeps the build it replaced.
pub(crate) fn folder(install_dir: &Path) -> PathBuf {
    install_dir.join(".ouro-v2-previous")
}

#[cfg(test)]
fn main_binary() -> String {
    format!("{TOOL_NAME}{}", std::env::consts::EXE_SUFFIX)
}

/// The kept build, when there is one.
pub(crate) fn kept(install_dir: &Path) -> Option<Record> {
    Record::read(&folder(install_dir).join(updater::current_main_binary().ok()?))
}

/// A build's release tag, or else its commit.
fn name(build: &Record) -> String {
    let short = build.commit.get(..12).unwrap_or(&build.commit);
    build.tag.clone().unwrap_or_else(|| short.to_owned())
}

pub(crate) fn same_build(a: &Record, b: &Record) -> bool {
    !a.commit.is_empty() && (&a.commit, &a.tag, a.dirty) == (&b.commit, &b.tag, b.dirty)
}

/// The hold on this install that still runs at `now_ms`.
pub(crate) fn hold(install_dir: &Path, now_ms: u64) -> Option<Hold> {
    let text = std::fs::read_to_string(folder(install_dir).join(HOLD_FILE)).ok()?;
    let hold: Hold = serde_json::from_str(&text).ok()?;
    (now_ms < hold.until_ms).then_some(hold)
}

fn waits_for_a_hold(install_dir: &Path, main: &str) -> bool {
    // Without the black box the compiler may leave the marker out of the binary.
    installed_has(install_dir, std::hint::black_box(WAITS), main)
}

pub(crate) fn installed_has(install_dir: &Path, marker: &[u8], main: &str) -> bool {
    std::fs::read(install_dir.join(main))
        .is_ok_and(|bytes| bytes.windows(marker.len()).any(|at| at == marker))
}

/// Holds automatic updates when release `to`, installed just now, is older than the `from` it
/// replaced.
pub(crate) fn hold_if_older(
    install_dir: &Path,
    from: Option<&str>,
    to: Option<&str>,
    now_ms: u64,
) -> Result<Option<Hold>, String> {
    hold_if_older_named(
        install_dir,
        from,
        to,
        now_ms,
        &updater::current_main_binary()?,
    )
}

pub(crate) fn hold_if_older_named(
    install_dir: &Path,
    from: Option<&str>,
    to: Option<&str>,
    now_ms: u64,
    main: &str,
) -> Result<Option<Hold>, String> {
    let (Some(from), Some(to)) = (from, to) else {
        return Ok(None);
    };
    // With no folder, this install replaced nothing.
    if !updater::is_newer(to, from) || !folder(install_dir).is_dir() {
        return Ok(None);
    }
    write_hold(install_dir, from, to, now_ms, main).map(Some)
}

/// The same after an update to release `to`, which someone `named` or which is the newest good one.
/// The hourly job would replace a release in `marked`, so one installed by name holds too. Going
/// back from a marked one holds only where the older build can't read marks: it would install the
/// marked one again.
pub(crate) fn hold_after(
    install_dir: &Path,
    from: Option<&str>,
    to: &str,
    named: bool,
    marked: &[BadRelease],
    now_ms: u64,
    main: &str,
) -> Result<Option<Hold>, String> {
    if !named && installed_has(install_dir, bad_release::marker(), main) {
        return Ok(None);
    }
    if !named || marked.is_empty() {
        return hold_if_older_named(install_dir, from, Some(to), now_ms, main);
    }
    // A first install has replaced nothing, so there is no folder yet.
    let kept = folder(install_dir);
    std::fs::create_dir_all(&kept).map_err(|e| format!("{}: {e}", kept.display()))?;
    let mut hold = write_hold(install_dir, from.unwrap_or("nothing"), to, now_ms, main)?;
    hold.named = Some(to.to_owned());
    save(install_dir, &hold)?;
    Ok(Some(hold))
}

fn write_hold(
    install_dir: &Path,
    from: &str,
    to: &str,
    now_ms: u64,
    main: &str,
) -> Result<Hold, String> {
    if !waits_for_a_hold(install_dir, main) {
        return Err(format!("{to} is from before updates could wait"));
    }
    let hold = Hold {
        from: from.to_owned(),
        until_ms: now_ms + HOLD_MS,
        named: None,
    };
    save(install_dir, &hold)?;
    Ok(hold)
}

pub(crate) fn save(install_dir: &Path, hold: &Hold) -> Result<(), String> {
    save_as(HOLD_FILE, install_dir, hold)
}

/// Keeps the hold an install just ended, for [`put_back`].
pub(crate) fn remember(install_dir: &Path, ended: Option<&Hold>) -> Result<(), String> {
    ended.map_or(Ok(()), |hold| save_as(HOLD_BEFORE, install_dir, hold))
}

fn save_as(file: &str, install_dir: &Path, hold: &Hold) -> Result<(), String> {
    let path = folder(install_dir).join(file);
    let text = serde_json::to_vec_pretty(hold).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Puts the kept build back. The build it replaces is kept in its place when `swap`, so the same
/// step undoes this one. Without `swap`, the hold is as it was before that install too.
pub(crate) fn put_back(install_dir: &Path, swap: bool) -> Result<(), String> {
    put_back_named(install_dir, swap, &updater::current_main_binary()?)
}

pub(crate) fn put_back_named(install_dir: &Path, swap: bool, main: &str) -> Result<(), String> {
    let staging = tempfile::Builder::new()
        .prefix(".ouro-v2-put-back-")
        .tempdir_in(install_dir)
        .map_err(|e| format!("{}: {e}", install_dir.display()))?;
    let mut staged = Vec::new();
    for binary in ouro_core::build::release_binaries() {
        let name = if binary == "ouro-v2" {
            main.to_owned()
        } else {
            format!("{binary}{}", std::env::consts::EXE_SUFFIX)
        };
        let kept = folder(install_dir).join(&name);
        if kept.is_file() {
            let to = staging.path().join(&name);
            std::fs::copy(&kept, &to).map_err(|e| format!("{}: {e}", kept.display()))?;
            staged.push((name, to));
        }
    }
    if !staged.iter().any(|(name, _)| name == main) {
        return Err(format!(
            "no earlier build is kept in {}",
            install_dir.display()
        ));
    }
    updater::install_binaries_atomically(install_dir, &staged, swap)?;
    if !swap {
        // The build is back either way, so a hold that can't be restored doesn't fail this.
        let kept = folder(install_dir);
        if std::fs::copy(kept.join(HOLD_BEFORE), kept.join(HOLD_FILE)).is_err() {
            let _ = std::fs::remove_file(kept.join(HOLD_FILE));
        }
    }
    Ok(())
}

/// What `--version --json` says of the hold and of the build `rollback` would return to.
pub(crate) fn info(install_dir: &Path, now_ms: u64) -> (Value, Value) {
    let hold = hold(install_dir, now_ms);
    let installed = updater::current_main_binary()
        .ok()
        .and_then(|main| Record::read(&install_dir.join(main)));
    // After the hourly job put a failed release back, the kept build is the installed one.
    let earlier =
        kept(install_dir).filter(|build| !installed.as_ref().is_some_and(|i| same_build(i, build)));
    (
        earlier.map_or(Value::Null, |build| build.info()),
        hold.map_or(
            Value::Null,
            |h| json!({"from": h.from, "until": ouro_arc::format_iso8601_utc(h.until_ms)}),
        ),
    )
}

/// `ouro-v2 rollback`.
pub(crate) fn command() -> ExecResult {
    let (out, text) = match updater::default_install_dir() {
        Ok(dir) => go_back(&dir, SystemClock.now_ms(), None),
        Err(why) => refused("rollback_failed", why),
    };
    crate::backup_cli::reply(out, text)
}

fn refused(code: &str, why: String) -> (OutcomeBuilder, String) {
    let fix = if crate::schema_compatibility::refused(&why) {
        crate::schema_compatibility::REPAIR.to_owned()
    } else if crate::schema_compatibility::busy(&why) {
        format!("run `{TOOL_NAME} rollback` again in a minute")
    } else {
        format!(
            "pick a release at https://github.com/{}/releases and run `{TOOL_NAME} update --version <tag>`",
            updater::DEFAULT_REPO
        )
    };
    (failure("rollback", code, why.clone(), fix), why)
}

/// How to undo a step back. The build that is installed now may be from before `rollback`.
fn undo(dir: &Path, replaced: Option<&Record>, main: &str) -> String {
    if waits_for_a_hold(dir, main) {
        return format!("`{TOOL_NAME} rollback` again undoes it");
    }
    match replaced.and_then(|build| build.tag.as_deref()) {
        Some(tag) => format!("`{TOOL_NAME} update --version {tag}` undoes it"),
        None => format!("the build it replaced is kept in {}", folder(dir).display()),
    }
}

/// Whether going back from the build in `dir` reaches an older release, or why not. After one
/// `rollback` the kept build is the newer one, and one with no release can't be compared.
pub(crate) fn kept_is_older(dir: &Path) -> Result<(), String> {
    let installed = Record::read(&dir.join(updater::current_main_binary()?));
    let (Some(installed), Some(earlier)) = (installed, kept(dir)) else {
        return Err(format!("no earlier build is kept in {}", dir.display()));
    };
    match (&earlier.tag, &installed.tag) {
        (Some(old), Some(new)) if updater::is_newer(old, new) => Ok(()),
        _ => Err(format!(
            "{}, the build kept beside {}, isn't known to be older",
            name(&earlier),
            name(&installed)
        )),
    }
}

/// `but` is an agent the caller restarts itself.
pub(crate) fn go_back(dir: &Path, now_ms: u64, but: Option<&Path>) -> (OutcomeBuilder, String) {
    let main = match updater::current_main_binary() {
        Ok(main) => main,
        Err(why) => return refused("rollback_failed", why),
    };
    let installed = Record::read(&dir.join(&main));
    let Some(earlier) = kept(dir) else {
        let why = format!("no earlier build is kept in {}", dir.display());
        return refused("no_previous_build", why);
    };
    if installed.as_ref().is_some_and(|i| same_build(i, &earlier)) {
        let why = format!(
            "{} is already installed, and nothing before it is kept",
            name(&earlier)
        );
        return refused("no_previous_build", why);
    }
    if let Err(why) = put_back(dir, true) {
        return refused("rollback_failed", why);
    }
    let from = installed.as_ref().map(name);
    let mut text = format!(
        "went from {} to {} in {}; {}",
        from.as_deref().unwrap_or("an unknown build"),
        name(&earlier),
        dir.display(),
        undo(dir, installed.as_ref(), &main)
    );
    let was = installed.as_ref().and_then(|i| i.tag.as_deref());
    let held = match (was, earlier.tag.as_deref()) {
        // A build with no release can't be compared, and the job leaves it alone; it wouldn't leave
        // the release that is back now alone.
        (None, Some(to)) => {
            write_hold(dir, from.as_deref().unwrap_or("a build"), to, now_ms, &main).map(Some)
        }
        (was, to) => hold_if_older(dir, was, to, now_ms),
    };
    text.push_str(&hold_says(&held));
    let mut out = OutcomeBuilder::done("rollback", &text);
    out.target = Some(AxRef {
        kind: "release".into(),
        id: name(&earlier),
        name: None,
    });
    let now = Record::read(&dir.join(main));
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(now.is_some_and(|n| same_build(&n, &earlier))),
        how: "read the installed build's own record after the swap".into(),
    };
    out.data = Some(json!({
        "from": installed.map(|i| i.info()),
        "to": earlier.info(),
        "install_dir": dir,
        "hold": info(dir, now_ms).1,
    }));
    crate::restart_onto(dir, but, &mut out, &mut text);
    (out, text)
}

/// The end of a sentence about an install, saying whether updates wait now. Only a Mac updates by
/// itself.
pub(crate) fn hold_says(held: &Result<Option<Hold>, String>) -> String {
    match held {
        _ if !cfg!(target_os = "macos") => String::new(),
        Ok(None) => String::new(),
        Ok(Some(hold)) => format!(". {}", capitalized(&hold.says(TOOL_NAME))),
        Err(why) => format!(
            ". Automatic updates could not be held ({why}), so an agent with `autoUpdate` on installs the newest release again at the next lull. To stay on this build, set `autoUpdate` to false in its agent.json"
        ),
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().map(|c| c.to_ascii_uppercase());
    first.into_iter().chain(chars).collect()
}

/// Installs with real build records, for tests here and in [`crate::minder`].
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod fixture {
    use super::*;

    pub(crate) fn commit(tag: &str) -> String {
        let sha: String = tag.bytes().map(|b| format!("{b:02x}")).collect();
        format!("{sha:0<40}")
    }

    /// Only the minder's tests ask, and they need Unix.
    #[cfg(unix)]
    pub(crate) fn tag(dir: &Path) -> String {
        Record::read(&dir.join(main_binary())).unwrap().tag.unwrap()
    }

    pub(crate) fn build(tag: &str) -> Vec<u8> {
        let sha = commit(tag);
        let record = format!("\x1eouro-v2-build:{sha}|{sha}|true|false|{tag}|{sha}|{sha}|\x1e");
        [
            record.as_bytes(),
            WAITS,
            bad_release::marker(),
            ouro_arc::compatibility::stamp(),
        ]
        .concat()
    }

    /// Installs a build as an update does: the engine and one sense.
    pub(crate) fn install(dir: &Path, tag: &str) {
        let staging = tempfile::tempdir_in(dir).unwrap();
        let sense = format!("sense-mail{}", std::env::consts::EXE_SUFFIX);
        let staged = [(main_binary(), build(tag)), (sense, tag.into())].map(|(name, bytes)| {
            let at = staging.path().join(&name);
            std::fs::write(&at, bytes).unwrap();
            (name, at)
        });
        updater::install_binaries_atomically(dir, &staged, true).unwrap();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::fixture::{build, install};
    use super::*;

    const NOW: u64 = 1_700_000_000_000;

    fn installed(dir: &Path) -> (String, String) {
        let sense = format!("sense-mail{}", std::env::consts::EXE_SUFFIX);
        (
            Record::read(&dir.join(main_binary())).unwrap().tag.unwrap(),
            std::fs::read_to_string(dir.join(sense)).unwrap(),
        )
    }

    #[test]
    fn rollback_goes_back_holds_updates_and_undoes_itself() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        install(dir, "v2-alpha.47");
        install(dir, "v2-alpha.48");

        let (out, text) = go_back(dir, NOW, None);
        assert!(out.error.is_none(), "{text}");
        assert_eq!(out.postcondition.holds, Some(true));
        assert!(
            text.contains("went from v2-alpha.48 to v2-alpha.47"),
            "{text}"
        );
        assert_eq!(installed(dir), ("v2-alpha.47".into(), "v2-alpha.47".into()));
        assert_eq!(hold(dir, NOW).unwrap().from, "v2-alpha.48");
        assert!(hold(dir, NOW + HOLD_MS - 1).is_some());
        assert_eq!(hold(dir, NOW + HOLD_MS), None);
        assert_eq!(
            text.contains("Automatic updates wait until"),
            cfg!(target_os = "macos"),
            "{text}"
        );
        assert_eq!(info(dir, NOW).0["version"], "v2-alpha.48");
        assert_eq!(info(dir, NOW).1["from"], "v2-alpha.48");

        // Back to the newer one: nothing is held.
        let (out, text) = go_back(dir, NOW, None);
        assert!(out.error.is_none(), "{text}");
        assert_eq!(installed(dir), ("v2-alpha.48".into(), "v2-alpha.48".into()));
        assert_eq!(hold(dir, NOW), None);
        assert!(!text.contains("wait until"), "{text}");
    }

    #[test]
    fn the_next_build_someone_installs_ends_the_hold() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        install(dir, "v2-alpha.47");
        install(dir, "v2-alpha.48");
        go_back(dir, NOW, None);
        // The same build again changes nothing, and what is kept stays.
        install(dir, "v2-alpha.47");
        assert!(hold(dir, NOW).is_some());
        assert_eq!(kept(dir).unwrap().tag.as_deref(), Some("v2-alpha.48"));
        install(dir, "v2-alpha.49");
        assert_eq!(hold(dir, NOW), None);
        assert_eq!(kept(dir).unwrap().tag.as_deref(), Some("v2-alpha.47"));
    }

    #[test]
    fn with_nothing_to_go_back_to_it_changes_nothing_and_names_the_way() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        install(dir, "v2-alpha.47");
        let refused = |says: &str| {
            let (out, text) = go_back(dir, NOW, None);
            let error = out.error.unwrap();
            assert_eq!(error.code, "no_previous_build");
            assert!(text.contains(says), "{text}");
            assert!(
                error.fix.unwrap().contains("ouro-v2 update --version"),
                "{text}"
            );
        };
        refused("no earlier build is kept");
        // As after the hourly job put a failed release back.
        install(dir, "v2-alpha.48");
        put_back(dir, false).unwrap();
        assert_eq!(installed(dir).0, "v2-alpha.47");
        refused("v2-alpha.47 is already installed");
        assert_eq!(info(dir, NOW).0, Value::Null);
        assert_eq!(installed(dir).0, "v2-alpha.47");
    }

    #[test]
    fn a_build_from_before_holds_is_not_said_to_wait() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        install(dir, "v2-alpha.47");
        let mut old = build("v2-alpha.47");
        for marker in [WAITS, bad_release::marker()] {
            let at = old
                .windows(marker.len())
                .position(|part| part == marker)
                .unwrap();
            old.drain(at..at + marker.len());
        }
        std::fs::write(dir.join(main_binary()), old).unwrap();
        install(dir, "v2-alpha.48");
        let (out, text) = go_back(dir, NOW, None);
        assert!(out.error.is_none(), "{text}");
        assert_eq!(hold(dir, NOW), None);
        // That build has no `rollback` either.
        assert!(
            text.contains("`ouro-v2 update --version v2-alpha.48` undoes it"),
            "{text}"
        );
        assert_eq!(
            text.contains("set `autoUpdate` to false"),
            cfg!(target_os = "macos"),
            "{text}"
        );
    }

    #[test]
    fn going_back_from_a_build_with_no_release_holds_too() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        install(dir, "v2-alpha.47");
        install(dir, "");
        assert_eq!(kept(dir).unwrap().tag.as_deref(), Some("v2-alpha.47"));
        let (out, text) = go_back(dir, NOW, None);
        assert!(out.error.is_none(), "{text}");
        assert!(hold(dir, NOW).is_some(), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_build_that_cannot_be_kept_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        install(dir, "v2-alpha.47");
        // As after someone once updated with sudo.
        use std::os::unix::fs::PermissionsExt;
        let mode = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(folder(dir), mode).unwrap();
        };
        std::fs::create_dir_all(folder(dir)).unwrap();
        mode(0o555);
        let staging = tempfile::tempdir_in(dir).unwrap();
        let staged = [main_binary(), "sense-mail".into()].map(|name| {
            let at = staging.path().join(&name);
            std::fs::write(&at, build("v2-alpha.48")).unwrap();
            (name, at)
        });
        let why = updater::install_binaries_atomically(dir, &staged, true).unwrap_err();
        mode(0o755);
        assert!(why.contains("Nothing was installed"), "{why}");
        assert_eq!(installed(dir), ("v2-alpha.47".into(), "v2-alpha.47".into()));
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_populated_kept_folder_cannot_partly_complete_a_rollback() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        install(dir, "v2-alpha.47");
        install(dir, "v2-alpha.48");
        std::fs::set_permissions(folder(dir), std::fs::Permissions::from_mode(0o555)).unwrap();
        let (out, text) = go_back(dir, NOW, None);
        std::fs::set_permissions(folder(dir), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(out.error.is_some(), "{text}");
        assert!(text.contains("Nothing was installed"), "{text}");
        assert_eq!(installed(dir), ("v2-alpha.48".into(), "v2-alpha.48".into()));
        assert_eq!(kept(dir).unwrap().tag.as_deref(), Some("v2-alpha.47"));
        assert!(hold(dir, NOW).is_none());
    }

    #[test]
    fn only_a_step_back_holds() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        // A first install replaces nothing, whatever version the CLI doing it has.
        assert_eq!(
            hold_if_older(dir, Some("v2-alpha.48"), Some("v2-alpha.47"), NOW),
            Ok(None)
        );
        install(dir, "v2-alpha.47");
        install(dir, "v2-alpha.48");
        for (from, to, held) in [
            (Some("v2-alpha.48"), Some("v2-alpha.47"), true),
            (Some("v2-alpha.47"), Some("v2-alpha.48"), false),
            (None, Some("v2-alpha.47"), false),
            (Some("v2-alpha.48"), None, false),
            (Some("not-installed"), Some("v2-alpha.47"), false),
        ] {
            let got = hold_if_older(dir, from, to, NOW).unwrap();
            assert_eq!(got.is_some(), held, "{from:?} to {to:?}");
        }
    }
}
