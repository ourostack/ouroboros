//! Keeping `ouro` (v1's CLI, still needed for vaults and setup) up to date on a Mac whose agents
//! all run on ouro-v2. Such a Mac has no v1 daemon and no v1 update job, so the hourly job in
//! [`crate::auto_update`] runs `ouro`'s own update pass, and nothing v1 is started or written.
//!
//! The pass has no say in ouro-v2's own update: what it did is kept for doctor's `ouro` line
//! ([`line`]) and changes nothing else.

use crate::TOOL_NAME;
use crate::auto_update::Agent;
use crate::doctor_report::Line;
use ouro_core::{Clock, SystemClock, ouro_cli};
use ouro_daemon::heart::launchd;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Doctor's area for [`line`].
pub(crate) const AREA: &str = "ouro";
/// v1's own update job, which older `ouro` releases install.
const V1_UPDATER: &str = "bot.ouro.updater";
// 45 min: this session for #3238 12-23, `ouro`'s own 10-minute limit for each install it may try
// (three sources) and for the one download, plus 5 for lookups and checks; derived from
// INSTALL_TIMEOUT_MS in src/heart/versioning/release-sources.ts.
const PASS_ENDS_WITHIN: Duration = Duration::from_secs(45 * 60);
// 3 passes: this session for #3238 12-23, the three hours after which `ouro status` calls its
// updater stale, so one lost connection or slow check isn't a red line; derived from formatUpdateStatusLine.
const TRANSIENT_IS_RED: u32 = 3;

// 4 days: this session for #3238 12-23, a guess: the job is hourly, and a laptop can sleep through
// a long weekend without its updates having stopped.
const STOPPED_AFTER_MS: u64 = 4 * 24 * 60 * 60 * 1000;

/// What the last pass did, in `~/.ouro-cli/auto-update-ouro.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Kept {
    pub at_ms: u64,
    pub ok: bool,
    pub says: String,
    /// Keep the original key so an older `ouro self-update status` sees the same streak.
    #[serde(rename = "unreachable")]
    pub slow_passes: u32,
    #[serde(default, skip_serializing)]
    pub check_timeouts: u32,
    #[serde(default, skip_serializing)]
    pub install_timeouts: u32,
    /// The agent whose `autoUpdate` kept the job from running a pass. Only the job sees every
    /// agent its install starts; doctor and `ouro` read the one in another folder here.
    #[serde(default)]
    pub held: Option<String>,
}

impl Kept {
    fn streak(&self) -> u32 {
        // Older records populated only the counter for the last kind of failure.
        self.slow_passes
            .max(self.check_timeouts)
            .max(self.install_timeouts)
    }
}

/// Who keeps this Mac's `ouro` up to date.
#[derive(Debug, PartialEq)]
enum Keeper {
    /// ouro-v2's hourly job, with the `ouro` it runs.
    Us(PathBuf),
    /// Nobody: this agent's `autoUpdate` is off, which holds both programs.
    Held(String),
    /// v1's own job, or v1 itself for an agent of its own.
    V1,
    /// There is no `ouro` here.
    NoOuro,
    /// `ouro` is already the native v2 program, maintained by its own update pass.
    Native,
}

fn keeper(home: &Path, agents: &[Agent], launchctl: launchd::Runner<'_>) -> Keeper {
    let ouro = home.join(".ouro-cli/bin/ouro");
    if !ouro.exists() {
        return Keeper::NoOuro;
    }
    if ouro_daemon::installation::Record::read(&ouro).is_some() {
        return Keeper::Native;
    }
    let Some(bundles) = v2_bundles(&home.join("AgentBundles")) else {
        return Keeper::V1;
    };
    let off = agents
        .iter()
        .filter(|a| !a.auto_update)
        .map(|a| a.name.clone());
    let off = off.chain(
        bundles
            .iter()
            .filter(|b| !updates_itself(b))
            .map(|b| name(b)),
    );
    if let Some(agent) = off.into_iter().next() {
        return Keeper::Held(agent);
    }
    if launchctl("launchctl", &["list", V1_UPDATER]).is_ok() {
        return Keeper::V1;
    }
    Keeper::Us(ouro)
}

fn name(bundle: &Path) -> String {
    bundle
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

pub(crate) fn object(file: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(file).ok()?;
    serde_json::from_str(&text).ok().filter(Value::is_object)
}

/// Whether `autoUpdate` lets the agent's programs update; off when the bundle can't be read, as in
/// [`crate::auto_update`].
fn updates_itself(bundle: &Path) -> bool {
    object(&bundle.join("agent.json"))
        .is_some_and(|agent| agent.get("autoUpdate").is_none_or(|on| *on == true))
}

/// The bundles in `folder` when ouro-v2 runs all of their agents; `None` when v1 runs one, or
/// there is no agent. It reads the bundles as v1's `agentsOnV2OnlyMachine`
/// (src/heart/daemon/v2-daemon.ts) does, so both programs agree on whose Mac this is. v1 also
/// counts a bundle an ouro-v2 daemon is serving; that one has the database looked for here.
fn v2_bundles(folder: &Path) -> Option<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).ok()?.flatten() {
        let bundle = entry.path();
        if bundle.extension().is_none_or(|e| e != "ouro") {
            continue;
        }
        let agent = object(&bundle.join("agent.json"));
        // v1 doesn't look inside a linked folder, so it can't tell that nothing runs there.
        let linked = entry.file_type().is_ok_and(|kind| kind.is_symlink());
        if !linked && agent.as_ref().is_some_and(|a| a["kind"] == "library") {
            continue;
        }
        if runs_on_v2(&bundle, agent.as_ref()) {
            found.push(bundle);
            continue;
        }
        match agent {
            Some(agent) if !linked && !v1_runs(&agent) => {}
            // One that doesn't parse may be v1's.
            None if !bundle.join("agent.json").exists() => {}
            _ => return None,
        }
    }
    found.sort();
    Some(found).filter(|f| !f.is_empty())
}

/// Whether the bundle is an ouro-v2 agent's, by the signs v1's `isV2Bundle` reads
/// (src/heart/daemon/v2-daemon.ts). `agent` is its agent.json, when that parses.
pub(crate) fn runs_on_v2(bundle: &Path, agent: Option<&Value>) -> bool {
    object(&bundle.join("bundle-meta.json")).is_some_and(|meta| meta["engine"] == "rust-v2")
        || bundle.join("state/ouro.db").exists()
        || agent.is_some_and(|a| a["providerFallback"].is_object())
}

/// Whether ouro-v2 runs the agent at `bundle`, or is meant to: by the signs [`runs_on_v2`] reads,
/// or a live daemon of its serving the bundle (v1's `runsOnOuroV2`, src/heart/daemon/v2-bundle.ts).
pub(crate) fn runs_on_ouro_v2(bundle: &Path) -> bool {
    runs_on_v2(bundle, object(&bundle.join("agent.json")).as_ref())
        || ouro_daemon::read_descriptor(bundle)
            .is_some_and(|daemon| ouro_core::turn::is_os_pid_alive(daemon.pid))
}

/// Whether the bundle is an agent v1 runs: it has v1's metadata and no sign of ouro-v2.
pub(crate) fn runs_on_v1(bundle: &Path) -> bool {
    object(&bundle.join("bundle-meta.json")).is_some() && !runs_on_ouro_v2(bundle)
}

/// The ouro-v2 agents in `folder` by name, each with its bundle and whether it is turned on. One
/// whose agent.json doesn't parse counts as on, so a command about it says what is wrong with it.
pub(crate) fn v2_agents(folder: &Path) -> BTreeMap<String, (PathBuf, bool)> {
    let bundles = std::fs::read_dir(folder).into_iter().flatten().flatten();
    bundles
        .map(|entry| entry.path())
        .filter(|bundle| bundle.extension().is_some_and(|e| e == "ouro"))
        .filter_map(|bundle| {
            let agent = object(&bundle.join("agent.json"));
            let is = |key: &str, value: Value| agent.as_ref().is_some_and(|a| a[key] == value);
            (!is("kind", "library".into()) && runs_on_v2(&bundle, agent.as_ref()))
                .then(|| (name(&bundle), (bundle, !is("enabled", false.into()))))
        })
        .collect()
}

/// Whether v1's daemon would run this agent: enabled, with a vault, sync or a sense other than
/// the terminal (`isManageableAgentConfig` in src/heart/daemon/agent-discovery.ts).
fn v1_runs(agent: &Value) -> bool {
    let filled = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
    let vault = filled(&agent["vault"]["email"]) && filled(&agent["vault"]["serverUrl"]);
    let sense = agent["senses"].as_object().is_some_and(|senses| {
        senses
            .iter()
            .any(|(name, sense)| name != "cli" && sense["enabled"] == true)
    });
    agent["enabled"] != false && (vault || agent["sync"]["enabled"] == true || sense)
}

fn kept_file(home: &Path) -> PathBuf {
    home.join(".ouro-cli/auto-update-ouro.json")
}

fn kept(home: &Path) -> Option<Kept> {
    let text = std::fs::read_to_string(kept_file(home)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Runs `ouro`'s update pass when it is ouro-v2's to run, and says what it did, for the job's log.
/// `agents` are those the job's install starts.
pub(crate) fn run(
    home: &Path,
    agents: &[Agent],
    launchctl: launchd::Runner<'_>,
    now_ms: u64,
) -> Option<String> {
    run_within(home, agents, launchctl, now_ms, PASS_ENDS_WITHIN)
}

fn run_within(
    home: &Path,
    agents: &[Agent],
    launchctl: launchd::Runner<'_>,
    now_ms: u64,
    time: Duration,
) -> Option<String> {
    let ouro = match keeper(home, agents, launchctl) {
        Keeper::Us(ouro) => ouro,
        Keeper::Held(agent) => {
            let kept = Kept {
                at_ms: now_ms,
                ok: true,
                says: held(&agent),
                held: Some(agent),
                ..Kept::default()
            };
            keep(home, &kept);
            return Some(kept.says);
        }
        Keeper::V1 | Keeper::NoOuro | Keeper::Native => return None,
    };
    let mut cmd = Command::new(ouro);
    cmd.args(["self-update", "--unattended"])
        .env("OURO_UNATTENDED", "1")
        // The one switch every installed `ouro` knows that keeps a pass from installing v1's
        // update job or touching v1's daemon. Without a test server's address beside it, which
        // the next line sees to, it still updates from the real releases.
        .env("OURO_SELF_UPDATE_E2E", "1")
        .env_remove("OURO_SELF_UPDATE_E2E_GITHUB_BASE");
    let deadline = Instant::now() + time;
    let mut partial = None;
    let output =
        ouro_cli::output_with_partial(&mut cmd, None, &|| Instant::now() >= deadline, &mut partial);
    Some(record_pass(home, now_ms, time, output, partial))
}

fn record_pass(
    home: &Path,
    now_ms: u64,
    time: Duration,
    output: std::io::Result<std::process::Output>,
    partial: Option<std::process::Output>,
) -> String {
    let (ok, says, slow) = match output {
        Ok(out) => {
            let says = said(&out);
            let slow = !out.status.success()
                && matches!(
                    says.split_once(':'),
                    Some(("unreachable" | "check-timed-out" | "install-timed-out", _))
                );
            (out.status.success(), says, slow)
        }
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            let stopped = format!(
                "`ouro self-update` was stopped after {} min",
                time.as_secs() / 60
            );
            let failed = partial.as_ref().and_then(|out| {
                let stderr = String::from_utf8_lossy(&out.stderr);
                // A missing release defers only if every source confirms it. Prefer a
                // completed error if another source already reported one.
                [
                    "self-update attempt failed: ",
                    "self-update attempt missing: ",
                ]
                .into_iter()
                .find_map(|prefix| stderr.lines().find_map(|line| line.strip_prefix(prefix)))
                .map(str::to_owned)
            });
            match failed {
                Some(why) => (false, format!("install-failed: {why}; {stopped}"), false),
                None => (false, stopped, true),
            }
        }
        Err(e) => (false, format!("`ouro` could not start: {e}"), false),
    };
    let pass = Kept {
        at_ms: now_ms,
        ok,
        says,
        slow_passes: if slow {
            kept(home).map_or(0, |last| last.streak()).saturating_add(1)
        } else {
            0
        },
        ..Kept::default()
    };
    keep(home, &pass);
    pass.says
}

fn keep(home: &Path, kept: &Kept) {
    let _ = serde_json::to_vec_pretty(kept).map(|text| std::fs::write(kept_file(home), text));
}

fn held(agent: &str) -> String {
    format!("`autoUpdate` is off for {agent}, so `ouro` updates only by hand")
}

/// The pass's own result, or why there is none.
fn said(out: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let result = stdout
        .lines()
        .chain(stderr.lines())
        .find_map(|l| l.trim().strip_prefix("self-update: "));
    if let Some(result) = result {
        return result.to_string();
    }
    if let Some(why) = ouro_cli::no_node(&out.stderr) {
        return why.into();
    }
    let last = stderr.lines().rev().find(|l| !l.trim().is_empty());
    match last {
        Some(last) if !out.status.success() => {
            format!("`ouro self-update` failed: {}", last.trim())
        }
        _ => format!("`ouro self-update` ended with {}", out.status),
    }
}

/// Doctor's `ouro` line, on a Mac where ouro-v2 keeps `ouro` up to date or an agent holds it.
pub(crate) fn line(home: &Path, launchctl: launchd::Runner<'_>) -> Option<Line> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    match keeper(home, &[], launchctl) {
        Keeper::Us(_) => Some(says(
            kept(home).as_ref(),
            std::env::current_exe()
                .ok()
                .and_then(|exe| installed_ms(&exe))
                .unwrap_or(u64::MAX),
            SystemClock.now_ms(),
        )),
        Keeper::Held(agent) => Some(Line::green(AREA, held(&agent))),
        Keeper::V1 | Keeper::NoOuro | Keeper::Native => None,
    }
}

/// When this build was installed; its first hourly job should have followed. The file's inode
/// change time says so, since release archives date every file 1970.
#[cfg(unix)]
fn installed_ms(exe: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let secs = u64::try_from(std::fs::metadata(exe).ok()?.ctime()).ok()?;
    secs.checked_mul(1000)
}

#[cfg(not(unix))]
fn installed_ms(_exe: &Path) -> Option<u64> {
    None
}

fn says(kept: Option<&Kept>, installed_ms: u64, now_ms: u64) -> Line {
    let stopped = |since: u64| now_ms.saturating_sub(since) > STOPPED_AFTER_MS;
    let start = || {
        red(format!(
            "`{TOOL_NAME}`'s hourly update job does it: `{TOOL_NAME} update --at-lull` starts that job now, or says why it can't"
        ))
    };
    let Some(kept) = kept else {
        if stopped(installed_ms) {
            let installed = ouro_arc::format_iso8601_utc(installed_ms);
            return Line {
                says: format!(
                    "no update check since this `{TOOL_NAME}` was installed at {installed}"
                ),
                ..start()
            };
        }
        return Line::green(
            AREA,
            format!("no update check yet; `{TOOL_NAME}`'s hourly update job does it"),
        );
    };
    let when = ouro_arc::format_iso8601_utc(kept.at_ms);
    if stopped(kept.at_ms) {
        return Line {
            says: format!("no update check since {when}: {}", kept.says),
            ..start()
        };
    }
    let streak = kept.streak();
    if kept.ok || (1..TRANSIENT_IS_RED).contains(&streak) {
        return Line::green(AREA, format!("last update check {when}: {}", kept.says));
    }
    if streak >= TRANSIENT_IS_RED {
        let problem = if kept.says.starts_with("unreachable:") {
            "updates are still waiting for a release source"
        } else {
            "updates keep timing out"
        };
        return Line {
            says: format!(
                "{problem} ({streak} slow passes in a row); last pass at {when}: {}",
                kept.says
            ),
            ..red("it is tried again within the hour; `ouro update` tries now".into())
        };
    }
    let fix = if Some(kept.says.as_str()) == ouro_cli::no_node(b"ouro needs Node ") {
        "`brew install node`; the next hourly check then finds it".into()
    } else if kept.says.starts_with("rejected:") || kept.says.starts_with("rolled-back:") {
        "wait for a newer release; `ouro update --check` shows what's available".into()
    } else {
        "it is tried again within the hour, which clears this line; `ouro update` tries now".into()
    };
    Line {
        says: format!("the update at {when} failed: {}", kept.says),
        ..red(fix)
    }
}

fn red(fix: String) -> Line {
    Line {
        area: AREA.into(),
        ok: false,
        fix: Some(fix),
        actor: Some("agent-runnable".into()),
        problem: Some("`ouro` can't update itself".into()),
        ..Line::default()
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    /// A home with an `ouro` that runs `script` for `self-update`, and the given bundles.
    struct Home(tempfile::TempDir);

    impl Home {
        fn new(script: &str, bundles: &[(&str, Value, Value)]) -> Self {
            let home = Home(tempfile::tempdir().unwrap());
            home.install(script);
            for (name, agent, meta) in bundles {
                let root = home.path().join(format!("AgentBundles/{name}.ouro"));
                std::fs::create_dir_all(&root).unwrap();
                std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
                std::fs::write(root.join("bundle-meta.json"), meta.to_string()).unwrap();
            }
            home
        }
        fn install(&self, script: &str) {
            let bin = self.path().join(".ouro-cli/bin");
            std::fs::create_dir_all(&bin).unwrap();
            let ouro = bin.join("ouro");
            // Only the child opens the script for writing. Otherwise a parallel test's fork
            // can inherit the writer until exec, and Linux refuses to run the script (ETXTBSY).
            let written = Command::new("/bin/sh")
                .args(["-c", r#"printf '%s' "$1" > "$2""#, "sh"])
                .arg(format!(
                    "#!/bin/sh\ncd \"$(dirname \"$0\")/..\"\n{script}\n"
                ))
                .arg(&ouro)
                .status()
                .unwrap();
            assert!(
                written.success(),
                "writing {} failed: {written}",
                ouro.display()
            );
            std::fs::set_permissions(&ouro, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        fn path(&self) -> &Path {
            self.0.path()
        }
        fn read(&self, file: &str) -> String {
            std::fs::read_to_string(self.path().join(".ouro-cli").join(file)).unwrap_or_default()
        }
        fn run(&self) -> Option<String> {
            run(self.path(), &[], &no_job, 1_000)
        }
        fn red(&self) -> bool {
            !says(kept(self.path()).as_ref(), 0, 2_000).ok
        }
    }

    fn no_job(_: &str, _: &[&str]) -> Result<String, String> {
        Err("no such job".into())
    }

    fn v2(agent: Value) -> (&'static str, Value, Value) {
        ("slugger", agent, json!({"engine": "rust-v2"}))
    }

    /// What installed releases do: without the switch a pass writes v1's update job and may
    /// start v1's daemon. They look for Node on PATH.
    const OLD_OURO: &str = r#"
[ "$*" = "self-update --unattended" ] || exit 9
case ":$PATH:" in *:/opt/homebrew/opt/node@22/bin:*) ;; *) echo "no node on PATH"; exit 7 ;; esac
if [ "$OURO_SELF_UPDATE_E2E" != 1 ]; then
  mkdir -p ../Library/LaunchAgents
  touch ../Library/LaunchAgents/bot.ouro.updater.plist ../Library/LaunchAgents/bot.ouro.daemon.plist
fi
[ -z "$OURO_SELF_UPDATE_E2E_GITHUB_BASE" ] || exit 8
echo 0.1.0-alpha.2744 > version
echo "self-update: updated: 0.1.0-alpha.2720 -> 0.1.0-alpha.2744""#;

    #[test]
    fn an_older_ouro_on_a_v2_only_mac_ends_on_the_newer_one_with_no_v1_job() {
        let home = Home::new(OLD_OURO, &[v2(json!({"providerFallback": {}}))]);
        std::fs::write(home.path().join(".ouro-cli/version"), "0.1.0-alpha.2720").unwrap();
        assert_eq!(
            home.run().unwrap(),
            "updated: 0.1.0-alpha.2720 -> 0.1.0-alpha.2744"
        );
        assert_eq!(home.read("version").trim(), "0.1.0-alpha.2744");
        assert!(
            !home.path().join("Library").exists(),
            "a v1 job was written"
        );
        assert!(!home.red());
    }

    #[test]
    fn either_native_ouro_is_not_sent_through_v1s_update_pass() {
        let home = Home::new("echo wrong-pass > wrong-pass", &[v2(json!({}))]);
        let sha = "1".repeat(40);
        let record = format!("\x1eouro-v2-build:{sha}|{sha}|true|false|v2-2.0.1|{sha}|{sha}|\x1e");
        std::fs::write(home.path().join(".ouro-cli/bin/ouro"), record).unwrap();
        assert_eq!(keeper(home.path(), &[], &no_job), Keeper::Native);
        assert_eq!(home.run(), None);
        assert_eq!(line(home.path(), &no_job), None);
        assert!(!home.path().join(".ouro-cli/wrong-pass").exists());
    }

    #[test]
    fn an_agent_with_auto_update_off_holds_ouro_too() {
        // The one that opts out need not be started by this install.
        let says_held = |who: &str| Some(held(who));
        for off in [json!(false), json!("no")] {
            let home = Home::new(OLD_OURO, &[v2(json!({"autoUpdate": off}))]);
            assert_eq!(home.run(), says_held("slugger"));
            assert_eq!(home.read("version"), "");
            assert_eq!(
                keeper(home.path(), &[], &no_job),
                Keeper::Held("slugger".into())
            );
        }
        let home = Home::new(OLD_OURO, &[v2(json!({}))]);
        let elsewhere = Agent {
            name: "boss".into(),
            root: "/elsewhere/boss.ouro".into(),
            auto_update: false,
        };
        assert_eq!(
            run(home.path(), &[elsewhere], &no_job, 1_000),
            says_held("boss")
        );
        assert_eq!(home.read("version"), "");
        // Doctor can't see that agent, so it reads the job's own word.
        let line = says(kept(home.path()).as_ref(), 0, 2_000);
        assert!(line.ok && line.says.contains("boss"), "{}", line.says);
    }

    #[test]
    fn a_mac_with_v1s_own_update_job_keeps_that_one() {
        let home = Home::new(OLD_OURO, &[v2(json!({}))]);
        let loaded = |program: &str, args: &[&str]| {
            assert_eq!((program, args), ("launchctl", &["list", V1_UPDATER][..]));
            Ok(String::new())
        };
        assert_eq!(run(home.path(), &[], &loaded, 1_000), None);
        assert_eq!(home.read("version"), "");
        assert!(line(home.path(), &loaded).is_none());
    }

    #[test]
    fn whose_mac_it_is() {
        let vault = json!({"email": "a@b", "serverUrl": "https://v"});
        let v1 = |agent: Value| ("butler", agent, json!({}));
        let ours = |extra: (&'static str, Value, Value)| {
            let home = Home::new(OLD_OURO, &[v2(json!({"vault": vault})), extra]);
            matches!(keeper(home.path(), &[], &no_job), Keeper::Us(_))
        };
        assert!(!ours(v1(json!({"vault": vault}))), "a v1 agent");
        assert!(!ours(v1(json!({"senses": {"teams": {"enabled": true}}}))));
        assert!(!ours(v1(json!("not an agent"))), "it may be v1's");
        assert!(ours(v1(json!({"vault": vault, "enabled": false}))));
        assert!(ours(v1(json!({"senses": {"cli": {"enabled": true}}}))));
        assert!(ours(v1(json!({"vault": vault, "kind": "library"}))));
        // An older v1 may have dropped the engine from bundle-meta.json.
        let by_lane = json!({"vault": vault, "providerFallback": {"outward": []}});
        assert!(ours(v1(by_lane)));
        // v1 can't see that nothing runs in a linked folder, so neither program counts it out.
        let linked = Home::new(OLD_OURO, &[v2(json!({}))]);
        let library = linked.path().join("elsewhere");
        std::fs::create_dir(&library).unwrap();
        std::fs::write(library.join("agent.json"), r#"{"kind":"library"}"#).unwrap();
        let link = linked.path().join("AgentBundles/guide.ouro");
        std::os::unix::fs::symlink(&library, link).unwrap();
        assert_eq!(keeper(linked.path(), &[], &no_job), Keeper::V1);
        let nobody = Home::new(OLD_OURO, &[]);
        assert_eq!(keeper(nobody.path(), &[], &no_job), Keeper::V1);
        let none = Home::new(OLD_OURO, &[v2(json!({}))]);
        std::fs::remove_file(none.path().join(".ouro-cli/bin/ouro")).unwrap();
        assert_eq!(keeper(none.path(), &[], &no_job), Keeper::NoOuro);
    }

    #[test]
    fn a_failed_pass_is_a_red_line_until_one_works() {
        let agents = [v2(json!({}))];
        let failing = "echo 'self-update: install-failed: npm said no'; exit 1";
        let home = Home::new(failing, &agents);
        assert_eq!(home.run().unwrap(), "install-failed: npm said no");
        let red = says(kept(home.path()).as_ref(), 0, 2_000);
        assert!(!red.ok && red.says.contains("npm said no"), "{}", red.says);
        assert!(red.fix.unwrap().contains("`ouro update` tries now"));

        home.install(OLD_OURO);
        let said = home.run().unwrap();
        assert!(!home.red(), "{said}");
        let stopped = says(kept(home.path()).as_ref(), 0, 2_000 + STOPPED_AFTER_MS);
        assert!(!stopped.ok && stopped.says.starts_with("no update check since"));
    }

    #[test]
    fn a_release_binary_dated_1970_was_installed_when_it_was_unpacked() {
        let home = tempfile::tempdir().unwrap();
        let exe = home.path().join("ouro-v2");
        std::fs::write(&exe, "").unwrap();
        let file = std::fs::File::options().write(true).open(&exe).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
        let ago = SystemClock.now_ms() - installed_ms(&exe).unwrap();
        assert!(ago < 60_000, "{ago} ms ago");
    }

    #[test]
    fn a_job_that_never_ran_is_red_once_it_should_have() {
        assert!(says(None, 1_000, 2_000).ok);
        let never = says(None, 1_000, 2_000 + STOPPED_AFTER_MS);
        assert!(!never.ok && never.fix.unwrap().contains("update --at-lull"));
    }

    #[test]
    fn a_start_failure_is_red_even_if_it_mentions_a_timeout() {
        let agents = [v2(json!({}))];
        let home = Home::new("echo 'ouro needs Node 22' >&2; exit 1", &agents);
        let said = home.run().unwrap();
        assert!(said.contains("needs Node 22 or newer"), "{said}");
        let line = says(kept(home.path()).as_ref(), 0, 2_000);
        assert!(!line.ok && line.fix.unwrap().contains("brew install node"));

        home.install("echo 'failed: was stopped after 45 min' >&2; exit 1");
        home.run().unwrap();
        assert!(home.red());
    }

    #[test]
    fn a_pass_deadline_after_a_completed_install_error_is_red_at_once() {
        let missing = "echo 'self-update attempt missing: npm-registry: ETARGET' >&2";
        let failed = "echo 'self-update attempt failed: npmjs: ETIMEDOUT' >&2";
        let both = format!("{missing}\n{failed}");
        let home = Home::new(missing, &[v2(json!({}))]);
        for (attempt, expected) in [
            (failed, "ETIMEDOUT"),
            (missing, "ETARGET"),
            (&both, "ETIMEDOUT"),
        ] {
            home.install(&format!("{attempt}\nexec sleep 60"));
            let detail =
                run_within(home.path(), &[], &no_job, 1_000, Duration::from_secs(2)).unwrap();
            assert!(
                home.red() && detail.contains(expected) && detail.contains("was stopped"),
                "{detail}"
            );
        }
        home.install(&format!(
            "{missing}\necho 'self-update: deferred: waiting for release'"
        ));
        assert_eq!(home.run().unwrap(), "deferred: waiting for release");
        assert!(!home.red());
        home.install(&format!("{failed}\necho 'self-update: updated: a -> b'"));
        assert_eq!(home.run().unwrap(), "updated: a -> b");
        assert!(!home.red());
    }

    #[test]
    fn a_whole_pass_deadline_is_red_only_on_the_third_pass() {
        let home = Home::new("exec sleep 60", &[v2(json!({}))]);
        let red = [1, 2, 3].map(|hour| {
            let now = hour * 3_600_000;
            let detail =
                run_within(home.path(), &[], &no_job, now, Duration::from_millis(200)).unwrap();
            assert!(detail.contains("was stopped"), "{detail}");
            !says(kept(home.path()).as_ref(), 0, now).ok
        });
        assert_eq!(red, [false, false, true]);
    }

    #[test]
    fn slow_passes_count_together_across_stages_and_reset_on_success_or_error() {
        let offline = "echo 'self-update: unreachable: no source answered'; exit 1";
        let slow = "echo 'self-update: install-timed-out: every source timed out installing b; staying on a'; exit 1";
        let check = "echo 'self-update: check-timed-out: --version timed out'; exit 1";
        let success = "echo 'self-update: updated: previous -> a'";
        let home = Home::new(success, &[v2(json!({}))]);
        let pass = |hour, script| {
            let now = hour * 3_600_000;
            home.install(script);
            run(home.path(), &[], &no_job, now).unwrap();
            says(kept(home.path()).as_ref(), 0, now)
        };
        let updated = pass(1_u64, success);
        let first = pass(3, slow);
        let second = pass(5, offline);
        assert!(updated.ok && first.ok && second.ok);
        let now = 7 * 3_600_000;
        record_pass(
            home.path(),
            now,
            PASS_ENDS_WITHIN,
            Err(std::io::ErrorKind::TimedOut.into()),
            None,
        );
        let third = says(kept(home.path()).as_ref(), 0, now);
        assert!(!third.ok && third.says.contains("was stopped after 45 min"));
        assert!(
            third.says.contains("updates keep timing out"),
            "{}",
            third.says
        );
        let recovered = pass(8, "echo 'self-update: updated: a -> b'");
        assert!(recovered.ok);
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            use std::io::Write;
            let rows = [updated, first, second, third, recovered]
                .map(|line| crate::doctor_report::row(&line, AREA.len()));
            writeln!(std::io::stdout(), "{}", rows.join("\n")).unwrap();
        }
        for (index, (script, red)) in [
            (check, false),
            (offline, false),
            (slow, true),
            (
                "echo 'self-update: install-failed: permission denied'; exit 1",
                true,
            ),
            (slow, false),
            (check, false),
            (offline, true),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(!pass(9 + index as u64, script).ok, red, "{script}");
        }
    }

    #[test]
    fn a_saved_check_streak_carries_over_to_the_next_slow_pass() {
        let home = Home::new(
            "echo 'self-update: unreachable: offline'; exit 1",
            &[v2(json!({}))],
        );
        std::fs::write(
            kept_file(home.path()),
            r#"{"at_ms":500,"ok":false,"says":"check-timed-out: --version timed out","unreachable":0,"check_timeouts":2}"#,
        ).unwrap();
        assert!(!home.red());
        home.run().unwrap();
        assert!(home.red());
    }

    #[test]
    fn all_source_install_timeouts_get_three_passes_but_a_mixed_error_is_red_at_once() {
        let slow = "echo 'self-update: install-timed-out: every source timed out installing b; staying on a'; exit 1";
        let mixed = "echo 'self-update: install-failed: npm-registry timed out; npmjs: permission denied'; exit 1";
        let home = Home::new(slow, &[v2(json!({}))]);
        let mut now = 0;
        let mut pass = || {
            now += 3_600_000;
            run(home.path(), &[], &no_job, now).unwrap();
            says(kept(home.path()).as_ref(), 0, now)
        };
        let lines = [pass(), pass(), pass(), pass()];
        assert_eq!(
            lines.each_ref().map(|line| line.ok),
            [true, true, false, false]
        );
        assert!(
            lines[2]
                .fix
                .as_ref()
                .unwrap()
                .contains("`ouro update` tries now")
        );
        home.install("echo 'self-update: updated: a -> b'");
        assert!(pass().ok);
        home.install(slow);
        assert!(pass().ok);
        home.install(mixed);
        let failed = pass();
        assert!(!failed.ok && failed.says.contains("permission denied"));
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            use std::io::Write;
            let rows = [&lines[0], &lines[1], &lines[2], &failed]
                .map(|line| crate::doctor_report::row(line, AREA.len()));
            writeln!(std::io::stdout(), "{}", rows.join("\n")).unwrap();
        }
        home.install(slow);
        assert!(pass().ok);
        assert!(pass().ok);
        home.install("echo 'self-update: check-timed-out: --version timed out'; exit 1");
        assert!(!pass().ok);
        home.install(slow);
        assert!(!pass().ok);
    }

    #[test]
    fn version_check_timeouts_count_towards_the_same_three_passes() {
        let slow = "echo 'self-update: check-timed-out: --version timed out'; exit 1";
        let home = Home::new(slow, &[v2(json!({}))]);
        let mut now = 0;
        let mut pass = || {
            now += 3_600_000;
            run(home.path(), &[], &no_job, now).unwrap();
            says(kept(home.path()).as_ref(), 0, now)
        };
        let first = pass();
        let second = pass();
        assert!(first.ok && second.ok);
        let third = pass();
        assert!(!third.ok && third.says.contains("--version timed out"));
        home.install("echo 'self-update: updated: a -> b'");
        let recovered = pass();
        assert!(recovered.ok);
        let rows = [first, second, third, recovered]
            .map(|line| crate::doctor_report::row(&line, AREA.len()));
        assert!(rows[2].contains("`ouro update` tries now"));
        assert!(rows[3].contains("green") && !rows[3].contains("Fix"));
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            use std::io::Write;
            writeln!(std::io::stdout(), "{}", rows.join("\n")).unwrap();
        }
        home.install(slow);
        assert!(pass().ok);
        assert!(pass().ok);
        home.install("echo 'self-update: unreachable: offline'; exit 1");
        assert!(!pass().ok);
        home.install(slow);
        assert!(!pass().ok);
    }

    #[test]
    fn doctor_waits_for_a_newer_release_after_a_rejection_or_rollback() {
        for result in [
            "rejected: b failed its pre-activation check: wrong version",
            "rejected: latest b failed its checks on this machine earlier; staying on a until a newer release ships",
            "rolled-back: b did not come up healthy; rolled back to a",
        ] {
            let home = Home::new(
                &format!("echo 'self-update: {result}'; exit 1"),
                &[v2(json!({}))],
            );
            assert_eq!(home.run().as_deref(), Some(result));
            let line = says(kept(home.path()).as_ref(), 0, 2_000);
            assert!(!line.ok);
            let row = crate::doctor_report::row(&line, AREA.len());
            assert!(
                row.contains("Fix (agent-runnable): wait for a newer release"),
                "{row}"
            );
            assert!(!row.contains("within the hour") && !row.contains("--at-lull"));
            if std::env::var_os("GITHUB_ACTIONS").is_some() {
                use std::io::Write;
                writeln!(std::io::stdout(), "{row}").unwrap();
            }
        }
    }

    #[test]
    fn a_lost_connection_is_red_only_when_it_lasts() {
        let offline = "echo 'self-update: unreachable: no source answered'; exit 1";
        let home = Home::new(offline, &[v2(json!({}))]);
        let red: Vec<bool> = (0..4)
            .map(|_| {
                home.run();
                home.red()
            })
            .collect();
        assert_eq!(red, [false, false, true, true]);
    }
}
