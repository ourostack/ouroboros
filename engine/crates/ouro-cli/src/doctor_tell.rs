//! `ouro-v2 doctor --tell <agent>`: tells one agent what is red. Each red line is sent when it
//! first turns red. Reminders after [`peers::SAY_AGAIN`] skip lines needing a person or owned by
//! open work. A habit that can't run and a keychain replaced at a past restart are said once. A
//! sign-in that ends soon is said once for each date, to one of the agent's copies
//! ([`copies::end_left_to_another`]), so its person is asked once.
//!
//! The agent hears that a line cleared once it has stayed green for [`STAYS_GREEN`]. One that is red
//! again sooner for the same problem starts no turn: it is counted, and the reminder or the clearing
//! says how often. That reminder counts from when the agent was last told, so a line that never
//! stops coming and going is still heard of. Only a line about messages ([`Line::about_messages`])
//! is told each time.
//!
//! Each agent's daemon runs this for its own doctor ([`peers::watch_own`]). With `--all`, run on a
//! schedule, it tells the agent about the whole fleet. Both keep what was told in one file, the
//! agent's own [`peers::doctor_said`], so neither repeats the other. A line is written there just
//! before it is sent. Ordinary failures restore the old state; a gap retains its immutable pending
//! message for retry. Each red line is
//! read again just before it is sent. What a `--probe` run told, only a `--probe` run can clear,
//! since the others don't look at all it did. Nor does a green read before the telling. A `--probe`
//! run that told what it had also marks [`peers::doctor_probed`], which the daemon's own run goes by.
//!
//! The first run after this Mac restarted finds services that haven't started yet. It names them
//! in one line, and the next run sends the ones still red. A restart is one since that file was
//! last written, which every run that told what it had does.
//!
//! A restart of one daemon is settled line by line. A red line that its start alone explains
//! ([`Line::settles`]) starts no turn until that daemon has been up for [`peers::SETTLES`], once for
//! one that keeps restarting ([`peers::Waits`]). Until then it counts as a line that couldn't be
//! read ([`left_alone`]), and a message about something else names it. The next run tells it if it
//! is still red: with `--all` the next scheduled one, or the peer watch if none comes
//! ([`peers::told_but_settling`]), and for the agent's own doctor also the daemon's, which comes
//! about ten minutes later because [`peers::doctor_probed`] is removed.

use crate::doctor_fleet::{INFRA, Member, Owner, REPAIRED};
use crate::doctor_report::{HABITS, LOGIN_AT_BOOT, Line, PEER_DARK, TURN_FAILED_AT, answers_area};
use crate::{ControlClient, Reached};
use ouro_core::{OsRng, random_hex};
use ouro_daemon::heart::copies;
use ouro_daemon::nerves::plugin_health;
use ouro_daemon::senses::peers;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How long a line stays green before its problem counts as over. The agent working on
/// ourostack/ouroboros#4566 chose 3 hours on 2026-12-29: the one line measured there came back
/// between 25 minutes and 2 hours after it cleared. A guess above those, from one Mac.
const STAYS_GREEN: Duration = Duration::from_secs(3 * 60 * 60);

// Only for matching notices persisted by earlier doctors.
const OLD_LOGIN: &str = "custody: macOS auto-login is configured, but this session does not prove that its password unlocks the login keychain";
const DOCTOR_META: &str = "$doctor";

/// Where versions before 2026-12-24 kept what was told, without times. Read until the agent's own
/// file exists.
fn told_before(home: &Path) -> PathBuf {
    home.join(".ouro-cli").join("doctor-told.json")
}

/// Each red line told in the file at `path`, by its [`key`], until the agent hears it cleared. One
/// with a `green_ms` isn't red now.
fn kept(path: &Path) -> BTreeMap<String, Value> {
    let kept: BTreeMap<String, Value> = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    named_backups(kept)
}

fn named_backups(kept: BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    kept.into_iter()
        .map(|(k, v)| (named_backup(&k, &v).unwrap_or(k), v))
        .collect()
}

/// The [`key`] now of a vault backup an older version told of. It reads what was said, since the
/// older key left out any word with a digit in it.
fn named_backup(key: &str, kept: &Value) -> Option<String> {
    let (agent, _) = key.split_once(" custody: ")?;
    let said = kept["says"].as_str().or(kept.as_str())?;
    let says = said.strip_prefix(&format!("{agent} custody: "))?;
    let problem = crate::doctor_custody::backup_problem_said(says)?;
    Some(format!(
        "{agent} {}",
        peers::problem("custody", Some(&problem), "")
    ))
}

/// The red [`INFRA`] lines the agent in `root` was told of and that haven't cleared: which problem
/// each is, and what it said, both from the service's name on.
pub(crate) fn infra_told(root: &Path) -> BTreeMap<String, String> {
    let bare = |s: &str| Some(s.strip_prefix(INFRA)?.trim_start().to_string());
    kept(&peers::doctor_said(root))
        .iter()
        .filter(|(_, v)| v["green_ms"].is_null())
        .filter_map(|(k, v)| Some((bare(k)?, bare(v["says"].as_str()?)?)))
        .collect()
}

/// When the line told as `key` last came back without a notice, or 0.
fn seen_back(back: &BTreeMap<String, u64>, key: &str) -> u64 {
    back.get(key).copied().unwrap_or(0)
}

/// How a run read what it tells.
#[derive(Default)]
pub(crate) struct Run {
    /// Each model was called live, and custody was checked.
    pub probe: bool,
    /// When it began to read.
    pub read_ms: u64,
    /// When this Mac started, for a run that may find services still starting.
    pub booted_ms: Option<u64>,
    /// The agent's copies, as [`copies::report`] lists them.
    pub copies: Value,
    /// Why the turn that hears this has no shell, when this machine can't give it one.
    pub no_shell: Option<String>,
}

/// The member to tell: a v2 agent on this machine.
fn target_of<'a>(target: &str, members: &'a [Member]) -> Result<&'a Member, String> {
    let here = |m: &&Member| m.agent == target && m.ssh.is_none() && !m.v1;
    let found = members.iter().find(here);
    found.ok_or_else(|| format!("{target} isn't a v2 agent on this machine in the fleet"))
}

/// A red line's identity across runs: its agent and which [`peers::problem`] it is.
fn key(agent: &str, l: &Line) -> String {
    let problem = peers::problem(&l.area, l.problem.as_deref(), &l.says);
    format!("{agent} {problem}")
}

/// Whether `area` is the line of an agent whose doctor gave no whole report. An infra service may be
/// called that too.
fn no_report(m: &Member, area: &str) -> bool {
    m.agent != INFRA && area == "doctor"
}

/// Whether `line` is red, but left alone for now because its daemon has just started.
fn left_alone(line: &Line) -> bool {
    line.ok && line.settles
}

/// What of `results` is told at `now`: lines a daemon's start explains are [`left_alone`] while
/// `waits` gives that daemon time.
fn settle(results: &Read, waits: &mut peers::Waits, now: u64) -> Read {
    let mut told = results.clone();
    for (m, lines) in &mut told {
        // Without a report nothing says how long the daemon has been up.
        if m.agent == INFRA || !lines.iter().any(|l| l.area == "lanes") {
            continue;
        }
        let can_wait =
            |l: &Line| !l.ok && l.settles && !l.about_messages && !peers::each_is_new(&key("", l));
        let up = lines.iter().find_map(|l| l.up).unwrap_or_default();
        let name = format!("{} {}", m.agent, m.ssh.as_deref().unwrap_or_default());
        if waits.leaves(&name, up, lines.iter().any(can_wait), now) {
            for line in lines.iter_mut().filter(|l| can_wait(l)) {
                line.ok = true;
            }
        }
    }
    told
}

/// Each member with lines [`left_alone`], and their areas.
fn settling(results: &Read) -> Vec<(&Member, Vec<String>)> {
    let areas = |lines: &[Line]| {
        let mut areas: Vec<String> = Vec::new();
        for line in lines.iter().filter(|l| left_alone(l)) {
            if !areas.contains(&line.area) {
                areas.push(line.area.clone());
            }
        }
        areas
    };
    let each = results.iter().map(|(m, lines)| (m, areas(lines)));
    each.filter(|(_, areas)| !areas.is_empty()).collect()
}

/// An unnamed check hasn't recovered just because a later report can name its plugins.
fn supersedes<'a>(key: &'a str, l: &Line) -> Option<&'a str> {
    if !l.plugin_fault() || l.problem.as_deref() == Some(ouro_daemon::PLUGIN_CHECK) {
        return None;
    }
    let end = key.find(ouro_daemon::PLUGIN_CHECK)? + ouro_daemon::PLUGIN_CHECK.len();
    Some(&key[..end])
}

/// Previous versions keyed loader errors by their prose, often losing the name's digits.
/// Recover it only from the original line. Never replay an unidentifiable error as a clear.
fn previous(key: &str, says: &str) -> Vec<(String, String)> {
    let unchanged = || vec![(key.into(), says.into())];
    let Some((agent, problem)) = key.split_once(" bundle: ") else {
        return unchanged();
    };
    if peers::plugin_fault("bundle", Some(problem)) {
        return unchanged();
    }
    let prefix = format!("{agent} bundle: ");
    let message = says.strip_prefix(&prefix).unwrap_or(says);
    let other = plugin_health::other_checks(message);
    if other.is_none() && !plugin_health::legacy(message) {
        return unchanged();
    }
    if problem != peers::steady(message) {
        return Vec::new();
    }
    let mut notices = Vec::new();
    for finding in plugin_health::findings(&Value::Null, true, [message]) {
        if finding.problem != ouro_daemon::PLUGIN_CHECK || other.is_some() {
            notices.push((
                format!("{prefix}{}", finding.problem),
                format!("{prefix}{}", finding.says),
            ));
        }
    }
    if let Some(other) = other.filter(|s| !s.is_empty()) {
        let says = format!("failing check(s): {other}");
        notices.push((
            format!("{prefix}{}", peers::steady(&says)),
            format!("{prefix}{says}"),
        ));
    }
    notices
}

fn confirmation(line: &Line) -> &str {
    if line.plugin_fault() {
        line.problem.as_deref().unwrap_or_default()
    } else {
        &line.area
    }
}

/// Whether this run could not read the line told as `key`: it didn't look at that agent, the
/// agent's doctor gave no whole report, or that area says part of it went unread. Nor has one cleared
/// that is [`left_alone`], nor an infra
/// service cleared while its one line is red for another reason.
fn unread(key: &str, results: &[(Member, Vec<Line>)]) -> bool {
    let of = |m: &Member| key.strip_prefix(&format!("{} ", m.agent));
    if results.iter().all(|(m, _)| of(m).is_none()) {
        return true;
    }
    results.iter().any(|(m, lines)| {
        let Some(line) = of(m) else {
            return false;
        };
        let reported = m.agent == INFRA
            || (lines.iter().any(|l| l.area == "lanes")
                && !lines.iter().any(|l| no_report(m, &l.area)));
        // Only an explicit retained result clears either generation of login alert. A later
        // replacement has a key of its own and doesn't clear the earlier one.
        if line == OLD_LOGIN || line.strip_prefix("custody: ").is_some_and(at_login) {
            return !reported
                || !lines
                    .iter()
                    .any(|l| l.problem.as_deref() == Some(LOGIN_AT_BOOT) && l.ok && !l.unread);
        }
        !reported
            || lines
                .iter()
                .filter(|l| l.unread || (m.agent == INFRA && !l.ok))
                .any(|l| match &l.problem {
                    Some(p) if l.ok && !l.settles => {
                        line == peers::problem(&l.area, Some(p), "")
                    }
                    _ => line.starts_with(&peers::unread_prefix(&l.area, l.problem.as_deref())),
                })
            || lines.iter().filter(|l| left_alone(l)).any(|l| {
                line == peers::problem(&l.area, l.problem.as_deref(), &l.says)
            })
            || lines
                .iter()
                .any(|l| (l.untried.iter()).any(|p| line == peers::problem(&l.area, Some(p), "")))
            // A sense red for something else says nothing about how long people wait.
            || lines
                .iter()
                .filter(|l| !l.ok || left_alone(l))
                .any(|l| line.starts_with(&format!("{}:", answers_area(&l.area))))
            || lines.iter().filter(|l| l.unread || !l.ok || left_alone(l)).any(|l| {
                let told = line.strip_prefix(&format!("{}: ", l.area));
                l.problem
                    .as_deref()
                    .zip(told)
                    .is_some_and(|(now, told)| crate::doctor_custody::may_still_be(now, told))
            })
            || lines
                .iter()
                .flat_map(|l| &l.unasked)
                .any(|entry| peers::covers(entry, line))
    })
}

/// Whether a line's `problem` is a login keychain replaced at a past restart.
fn at_login(problem: &str) -> bool {
    problem.starts_with(LOGIN_AT_BOOT)
}

// A replacement names its boot, but only the undated "retained" result clears it.
fn login_clearance(agent: &str) -> String {
    format!("{agent} custody: {LOGIN_AT_BOOT}")
}

fn actionable(line: &Line) -> bool {
    !peers::needs_person(line.actor.as_deref()) && !line.owner.as_ref().is_some_and(Owner::open)
}

fn reminder_due(line: &Line, at: u64, now: u64) -> bool {
    // Checking the affected sign-ins can't change what happened at boot.
    let once = line.area == HABITS
        || line.ends_ms.is_some()
        || line.problem.as_deref().is_some_and(at_login)
        || ouro_daemon::senses::events::is_gap(&line.area, line.problem.as_deref());
    !once && actionable(line) && peers::say_again(at, now)
}

/// What is new since `told`: each red line not yet told (with its key), and each told key whose
/// line is no longer red. A line that wasn't read this time has not cleared.
pub(crate) fn news<'a>(
    results: &'a [(Member, Vec<Line>)],
    told: &BTreeMap<String, String>,
) -> (Vec<(String, &'a Member, &'a Line)>, Vec<String>) {
    let red: Vec<_> = results
        .iter()
        .flat_map(|(m, lines)| {
            lines
                .iter()
                .filter(|l| {
                    !l.ok
                        && (m.ssh.is_none() || peers::concerns_a_peer(&l.area, l.actor.as_deref()))
                })
                .map(move |l| (key(&m.agent, l), m, l))
        })
        .collect();
    // Two machines or lanes can share a key. Tell it once, with the fix the agent can make.
    let mut fresh: Vec<(String, &Member, &Line)> = Vec::new();
    for line in &red {
        if told.contains_key(&line.0)
            || peers::plugins_already_named(&line.0, line.2.problem.as_deref(), told.keys())
        {
            continue;
        }
        if let Some(previous) = fresh.iter_mut().find(|(k, _, _)| *k == line.0) {
            if !actionable(previous.2) && actionable(line.2) {
                *previous = line.clone();
            }
        } else {
            fresh.push(line.clone());
        }
    }
    let cleared = told
        .keys()
        .filter(|k| {
            (peers::gap_source(k).is_none()
                || peers::gap_source(k).is_some_and(|source| {
                    *k == &format!(
                        "{source} events: {}",
                        ouro_daemon::senses::events::MISSED_EVENTS
                    ) && results.iter().any(|(member, lines)| {
                        member.agent == source
                            && lines
                                .iter()
                                .any(|line| line.area == "events" && line.ok && !line.unread)
                    })
                }))
                && !red
                    .iter()
                    .any(|(r, _, l)| r == *k || supersedes(r, l) == Some(k.as_str()))
                && !unread(k, results)
        })
        .cloned()
        .collect();
    (fresh, cleared)
}

/// Each red line in `results` that was never told, or was so long `at` ago that it is said again.
fn to_say<'a>(
    results: &'a Read,
    at: &BTreeMap<String, u64>,
    now: u64,
) -> Vec<(String, &'a Member, &'a Line)> {
    let (mut red, _) = news(results, &BTreeMap::new());
    red.retain(|(k, _, l)| {
        !peers::plugins_already_named(k, l.problem.as_deref(), at.keys())
            && at.get(k).is_none_or(|&at| reminder_due(l, at, now))
    });
    red
}

/// Members with the lines read from each.
type Read = Vec<(Member, Vec<Line>)>;

fn receipt_failed(
    target: &str,
    fresh: &[(String, &Member, &Line)],
    left: &[String],
    error: &str,
    no_shell: Option<&str>,
    send: &dyn Fn(&str, &str) -> Result<(), String>,
) -> Value {
    let other: Vec<_> = fresh
        .iter()
        .filter(|(key, _, _)| peers::gap_source(key).is_none())
        .cloned()
        .collect();
    let sent = if other.is_empty() {
        Ok(false)
    } else {
        send(
            &message(
                &other,
                &[],
                &[],
                &BTreeMap::new(),
                None,
                left,
                "`ouro-v2 doctor --all`",
                no_shell,
            ),
            &format!("doctor:{}", now_ms()),
        )
        .map(|()| true)
    };
    json!({"agent":target,"sent":sent.as_ref().is_ok_and(|sent| *sent),"recorded":false,
        "new_red":other.len(),"withheld_gaps":fresh.len()-other.len(),
        "error":format!("{error}; gap notices withheld; unrelated notices are unrecorded{}",
            sent.err().map_or_else(String::new, |error| format!("; unrelated delivery failed: {error}")))})
}

/// What the agent hears of the line told as `key` once it is no longer red: when the agent was
/// first told of it (`since`, unknown when an older version or the daemon itself told it) and when
/// doctor last noted it (`at`). Its words then are marked as such, since their ages and counts were
/// only true at that moment. `results` says whether its area is green now. While it isn't, another
/// problem may only hide this one, so the notice doesn't call it over. Nor does it call an area
/// green that doctor calls unproven, or of which something in `held` was told and has not cleared.
/// `reds` is how often it turned red, when more than once.
/// One with no line at all may not have been looked at, as when a sense is off or no daemon runs to
/// ask.
fn cleared_line(
    key: &str,
    told: &str,
    since: Option<u64>,
    at: u64,
    reds: Option<&u64>,
    results: &Read,
    held: &[&String],
) -> String {
    let read = || (results.iter()).flat_map(|(m, lines)| lines.iter().map(move |l| (m, l)));
    // A service's name may hold a colon of its own, so the longest that fits is the one.
    let name_of = |key: &str| {
        read()
            .map(|(m, l)| format!("{} {}", m.agent, l.area))
            .filter(|name| key.starts_with(&format!("{name}: ")))
            .max_by_key(String::len)
            .unwrap_or_else(|| key.split_once(": ").map_or(key, |(name, _)| name).into())
    };
    let name = name_of(key);
    let any = |is: fn(&Line) -> bool| {
        read().any(|(m, l)| is(l) && format!("{} {}", m.agent, l.area) == name)
    };
    let now = if any(|l| !l.ok) {
        "still red, but no longer for this"
    } else if any(Line::unproven) || held.iter().any(|k| name_of(k) == name) {
        "no longer red for this, but not proven green"
    } else if any(|_| true) {
        "green now"
    } else {
        "no longer listed"
    };
    let said = told.strip_prefix(&format!("{name}: ")).unwrap_or(told);
    let time = ouro_arc::format_iso8601_utc;
    let when = match since {
        Some(since) if since == at => format!("You were first told at {}. It said then", time(at)),
        Some(since) => format!(
            "You were first told at {}. It said at {}",
            time(since),
            time(at)
        ),
        None => format!("Doctor last noted it at {}. It said then", time(at)),
    };
    let often = reds.map_or_else(String::new, |n| format!(" It turned red {n} times."));
    format!("{name}: {now}.{often} {when}: {said}")
}

/// The message the agent gets: each newly red line with its fix, what `cleared` (each a
/// [`cleared_line`]), then what doctor `repaired`, since a repair can change the agent's own files.
/// `earlier` has what goes before a line the agent was told of before, and `left` says which red
/// lines aren't here ([`peers::settling_note`]). `no_shell` is why the turn that hears this has no
/// shell: it is told where a fix that takes a command can run.
#[allow(clippy::too_many_arguments)]
pub(crate) fn message(
    fresh: &[(String, &Member, &Line)],
    cleared: &[String],
    repaired: &[String],
    earlier: &BTreeMap<String, String>,
    restart: Option<(u64, Vec<String>)>,
    left: &[String],
    whole: &str,
    no_shell: Option<&str>,
) -> String {
    let mut out = Vec::new();
    if let Some((at_ms, starting)) = restart {
        out.push(format!(
            "Doctor: this Mac restarted at {}. Not working yet, and maybe still starting: {}. Nothing to do now: any still red on the next run is sent then, with its fix.",
            ouro_arc::format_iso8601_utc(at_ms),
            starting.join(", ")
        ));
    }
    if !fresh.is_empty() {
        out.push(format!(
            "Doctor: {} red line(s) for you. Reminders after {} hours skip fixes that need a \
             person or have an open owner. You'll hear once a line has stayed green for {} hours. \
             One that is red again sooner for the same problem is counted until the next reminder, \
             unless it is about messages.",
            fresh.len(),
            peers::SAY_AGAIN.as_secs() / 3600,
            STAYS_GREEN.as_secs() / 3600
        ));
        if let Some(why) = no_shell
            && fresh
                .iter()
                .any(|(_, _, l)| l.fix.is_some() && actionable(l))
        {
            // The same step left twice from here is one request, and starts nothing again.
            let at = ouro_arc::format_iso8601_utc(now_ms());
            out.push(format!(
                "This turn has no shell, so don't try a command in it: this machine can't confine \
                 one ({why}). Where one of your other tools makes the fix, use that. Leave a fix \
                 that is yours to make and takes a command with `family_request`, with its line as \
                 the `evidence` and `{at}` in the `step`, so a fix left before isn't taken for \
                 this one: a turn of yours that has a shell then starts by itself, checks it and \
                 runs it."
            ));
        }
        for (k, m, l) in fresh {
            let still = earlier.get(k).map_or("", String::as_str);
            let fix = match (&l.fix, &l.actor) {
                (Some(f), Some(a)) => format!(" Fix ({a}): {f}"),
                (Some(f), None) => format!(" Fix: {f}"),
                _ => String::new(),
            };
            let dot = if fix.is_empty() && l.owner.is_some() {
                ""
            } else {
                "."
            };
            out.push(format!(
                "- {} {}: {still}{}{dot}{fix}{}",
                m.agent,
                l.area,
                l.says,
                l.owner_note()
            ));
        }
    }
    if !cleared.is_empty() {
        out.push("Doctor: no longer listed as red:".into());
        out.extend(cleared.iter().map(|c| format!("- {c}")));
    }
    if !repaired.is_empty() {
        out.push("Doctor repaired this by itself:".into());
        out.extend(repaired.iter().map(|r| format!("- {r}")));
    }
    out.extend(left.iter().cloned());
    out.push(format!("The whole picture: {whole}."));
    out.join("\n")
}

/// Tells `target` (an agent on this machine in the fleet) what is new, through its running
/// daemon, and records it. `again` reads members once more, and `booted_ms` is when this Mac
/// started; `send` is [`send`]. Answers what it did, for the outcome's `data.told`.
pub(crate) fn tell(
    target: &str,
    members: &[Member],
    results: &mut Read,
    home: &Path,
    run: Run,
    again: &dyn Fn(&[Member]) -> Read,
    send: &dyn Fn(&str, &str) -> Result<(), String>,
) -> Value {
    let own_member = match target_of(target, members) {
        Ok(m) => m,
        Err(error) => return json!({"agent": target, "sent": false, "error": error}),
    };
    let own = own_member.local_root(Some(home));
    let path = peers::doctor_said(&own);
    let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let recorded_at = modified(&path);
    let recorded_bytes = std::fs::read(&path).ok();
    let shared = recorded_bytes
        .as_ref()
        .map(|bytes| serde_json::from_slice::<BTreeMap<String, Value>>(bytes));
    let adopted = shared.as_ref().is_some_and(|result| {
        result.as_ref().is_ok_and(|kept| {
            kept.get(DOCTOR_META)
                .is_some_and(|meta| meta["adopted_home"] == true)
        })
    });
    let from = if adopted || recorded_at.is_some_and(|at| at != std::time::UNIX_EPOCH) {
        path.clone()
    } else {
        told_before(home)
    };
    let last_run = modified(&from).filter(|at| from != path || *at != std::time::UNIX_EPOCH);
    let adopting = adopted || (from != path && last_run.is_some());
    let (mut kept, mut receipt_error): (BTreeMap<String, Value>, Option<String>) =
        match std::fs::read(&from) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(kept) => (kept, None),
                Err(error) => (
                    BTreeMap::new(),
                    Some(format!("cannot read doctor notice state: {error}")),
                ),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (BTreeMap::new(), None),
            Err(error) => (
                BTreeMap::new(),
                Some(format!("cannot read doctor notice state: {error}")),
            ),
        };
    if from != path
        && let Some(shared) = shared
    {
        match shared {
            Ok(shared) => kept.extend(shared),
            Err(error) => {
                receipt_error = Some(format!("cannot read doctor notice state: {error}"));
            }
        }
    }
    kept = named_backups(kept);
    let mut unresolved = BTreeMap::new();
    let mut retries = BTreeMap::new();
    let mut gap_error = None;
    for (key, receipt) in kept.clone() {
        if receipt["pending"] == true {
            match peers::gap_delivery(&own, &receipt) {
                Ok(peers::GapDelivery::Missing) => {
                    if peers::gap_source(&key).is_some() && receipt["message"].is_string() {
                        retries.insert(key.clone(), receipt.clone());
                    } else {
                        kept.remove(&key);
                    }
                }
                Ok(peers::GapDelivery::Pending) => {
                    unresolved.insert(key, receipt);
                }
                Ok(peers::GapDelivery::Delivered) => {}
                Err(error) => {
                    gap_error = Some(format!("cannot read missed-events delivery state: {error}"));
                    unresolved.insert(key, receipt);
                }
            }
        }
    }
    let now = now_ms();
    let waits_before = peers::Waits::load(&own);
    let mut waits = waits_before.clone();
    // The wait has to be on disk before a line gets it, or each run would start it again.
    let mut told_from = |results: &Read| {
        let told = settle(results, &mut waits, now);
        if waits == waits_before || waits.save(&own).is_ok() {
            told
        } else {
            results.clone()
        }
    };
    let first = told_from(results);
    // Only a run that probes clears what one told. Older versions kept only what it said, so that
    // may be one of those.
    let mut probed = BTreeMap::new();
    let mut at = BTreeMap::new();
    let mut told = BTreeMap::new();
    let mut turns = BTreeMap::new();
    for (key, record) in &kept {
        let Some(says) = record["says"].as_str().or(record.as_str()) else {
            continue;
        };
        let when = record["at_ms"].as_u64().or(last_run.map(ms)).unwrap_or(now);
        for (k, safe) in previous(key, says) {
            *probed.entry(k.clone()).or_insert(false) |= record["probe"] != false;
            if at.get(&k).is_none_or(|&prior| when >= prior) {
                at.insert(k.clone(), when);
                turns.insert(k.clone(), record.get("peer_turn").cloned());
                told.insert(k, safe);
            }
        }
    }
    // Adopt a pre-gap-identity receipt without announcing the same historical loss again.
    for (m, lines) in &first {
        for line in lines
            .iter()
            .filter(|line| ouro_daemon::senses::events::is_gap(&line.area, line.problem.as_deref()))
        {
            let legacy = format!(
                "{} events: {}",
                m.agent,
                ouro_daemon::senses::events::MISSED_EVENTS
            );
            let key = key(&m.agent, line);
            let since = line.problem.as_deref().and_then(peers::gap_since);
            let was_told =
                since.is_some_and(|since| at.get(&legacy).is_some_and(|at| *at >= since));
            if key != legacy
                && was_told
                && let Some(says) = told.remove(&legacy)
            {
                told.insert(key.clone(), says);
                if let Some(time) = at.remove(&legacy) {
                    at.insert(key.clone(), time);
                }
                if let Some(probe) = probed.remove(&legacy) {
                    probed.insert(key.clone(), probe);
                }
                if let Some(receipt) = retries.remove(&legacy) {
                    retries.insert(key.clone(), receipt);
                }
                if let Some(receipt) = unresolved.remove(&legacy) {
                    unresolved.insert(key.clone(), receipt);
                }
                if let Some(turn) = turns.remove(&legacy) {
                    turns.insert(key, turn);
                }
            }
        }
    }
    // Only the first look repairs. An agent elsewhere hears of its own.
    let repaired: Vec<String> = first
        .iter()
        .filter(|(m, _)| m.agent == target)
        .flat_map(|(_, lines)| lines.iter().filter(|l| l.area == REPAIRED))
        .map(|l| l.says.clone())
        .collect();
    // When each was first told. Older versions didn't keep it.
    let mut since: BTreeMap<String, u64> = kept
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), v["since_ms"].as_u64()?)))
        .collect();
    // When each was first read green, if it hasn't been seen red since, and how often each turned
    // red since the agent was first told.
    let count = |name: &str| -> BTreeMap<String, u64> {
        kept.iter()
            .filter_map(|(k, v)| Some((k.clone(), v[name].as_u64()?)))
            .collect()
    };
    let was_green = count("green_ms");
    let (mut green, mut reds) = (was_green.clone(), count("reds"));
    // When each last came back with no notice sent. `at` stays when the agent was told, which
    // reminders count from.
    let mut back = count("back_ms");
    let over = |since: u64| now.saturating_sub(since) >= STAYS_GREEN.as_millis() as u64;
    // The agent's daemon woke it for a dark peer itself, so that line is only said again later.
    for (k, _, l) in news(&first, &told).0 {
        if l.problem.as_deref() == Some(PEER_DARK) && k.starts_with(&format!("{target} ")) {
            at.insert(k.clone(), now);
            probed.insert(k.clone(), run.probe);
            told.insert(k, format!("{target} peers: {}", l.says));
        }
    }
    // The date each sign-in's end was told with, and why this copy wasn't told of it.
    let mut ends: BTreeMap<String, (u64, Option<String>)> = kept
        .iter()
        .filter_map(|(k, v)| {
            let quiet = v["quiet"].as_str().map(str::to_string);
            Some((k.clone(), (v["ends_ms"].as_u64()?, quiet)))
        })
        .collect();
    for (k, m, l) in news(&first, &BTreeMap::new()).0 {
        let Some(date) = l.ends_ms else { continue };
        let was = ends
            .get(&k)
            .filter(|(told, _)| peers::same_end(*told, date));
        if let Some((_, None)) = was {
            continue;
        }
        // The date it was told with, so that small steps don't add up unseen.
        let date = was.map_or(date, |(told, _)| *told);
        let held = was.is_some_and(|(_, quiet)| quiet.as_deref() == Some(peers::HELD));
        // The copy before this one in line has had its turn to be told.
        let waited = held
            && at
                .get(&k)
                .is_some_and(|&at| now.saturating_sub(at) >= peers::READ_EVERY.as_millis() as u64);
        // Another agent's own doctor tells that agent.
        let left = if m.agent == target {
            copies::end_left_to_another(&run.copies, &k, date, was.is_some() && !held)
                .filter(|quiet| !(waited && *quiet == peers::HELD))
        } else {
            Some(peers::ELSEWHERE)
        };
        let Some(quiet) = left else {
            at.remove(&k);
            since.remove(&k);
            probed.remove(&k);
            told.remove(&k);
            ends.remove(&k);
            continue;
        };
        if !held {
            at.insert(k.clone(), now);
            since.insert(k.clone(), now);
        }
        probed.insert(k.clone(), run.probe || probed.get(&k) == Some(&true));
        told.insert(k.clone(), format!("{} {}: {}", m.agent, l.area, l.says));
        ends.insert(k, (date, Some(quiet.into())));
    }
    let mut say_at = at.clone();
    for key in retries.keys() {
        say_at.remove(key);
    }
    for (key, &since) in &green {
        if since <= run.read_ms {
            say_at.remove(key);
        } else {
            // Another run read it green after this one read it red.
            say_at.insert(key.clone(), now);
        }
    }
    let mut was_red: Vec<(Member, String)> = to_say(&first, &say_at, now)
        .into_iter()
        .map(|(_, m, l)| (m.clone(), confirmation(l).to_owned()))
        .collect();
    let mut doubted: Vec<Member> = was_red.iter().map(|(m, _)| m.clone()).collect();
    doubted.dedup();
    // One left alone at the first look may be past its time at the second.
    for (m, areas) in settling(&first) {
        was_red.extend(areas.into_iter().map(|area| (m.clone(), area)));
    }
    if !doubted.is_empty() {
        // A second look that got no whole report says nothing about what a whole first one read.
        // Nor does a service it couldn't check.
        for (m, mut lines) in again(&doubted) {
            if let Some(read) = results.iter_mut().find(|(r, _)| *r == m) {
                let cut_short = |lines: &[Line]| {
                    let line = lines.iter().find(|l| no_report(&m, &l.area))?;
                    Some(line.got_to)
                };
                // Of two cut short, the later stands if it got as far: a line may read green
                // until the live check of it that comes after.
                if let Some(now) = cut_short(&lines)
                    && (cut_short(&read.1).is_none_or(|was| now < was)
                        // Pre-report snapshots have no comparable count of checks.
                        || (now == 0 && read.1.iter().any(|line| !no_report(&m, &line.area))))
                {
                    continue;
                }
                for l in lines.iter_mut().filter(|l| m.agent == INFRA && l.unread) {
                    if let Some(red) = read
                        .1
                        .iter()
                        .find(|r| r.area == l.area && !r.ok && !r.unread)
                    {
                        *l = red.clone();
                    }
                }
                read.1 = lines;
            }
        }
    }
    let results = &told_from(results);
    let settling = settling(results);
    let left: Vec<String> = settling
        .iter()
        .map(|(m, areas)| {
            let whose = if *m == own_member {
                "Your".into()
            } else {
                format!("{}'s", m.agent)
            };
            peers::settling_note(&whose, areas)
        })
        .collect();
    let waiting_to_settle: Vec<String> = settling
        .iter()
        .flat_map(|(m, areas)| areas.iter().map(|area| format!("{} {area}", m.agent)))
        .collect();
    // Time in which a line is left alone isn't time it was green. One already green for long enough
    // is news if it is still red after that.
    for (m, lines) in results {
        for line in lines.iter().filter(|l| left_alone(l)) {
            if let Some(since) = green.get_mut(&key(&m.agent, line)).filter(|s| !over(**s)) {
                *since = now;
            }
        }
    }
    let mut fresh = to_say(results, &say_at, now);
    fresh.retain(|(key, _, _)| !unresolved.contains_key(key));
    let mut cleared = news(results, &told).1;
    // Another run may have told of a failure since this one read that line as green.
    cleared.retain(|k| (run.probe || !probed[k]) && at[k].max(seen_back(&back, k)) <= run.read_ms);
    for key in cleared.extract_if(.., |key| peers::gap_source(key).is_some()) {
        told.remove(&key);
        at.remove(&key);
        probed.remove(&key);
        retries.remove(&key);
        unresolved.remove(&key);
    }
    // What this copy wasn't told it doesn't hear cleared.
    let quiet = |k: &String| ends.get(k).is_some_and(|(_, quiet)| quiet.is_some());
    for k in cleared.extract_if(.., |k| quiet(k)) {
        told.remove(&k);
    }
    // A sign-in's end, a failed turn and a restart's keychain don't come and go, so each is over at
    // once.
    cleared.retain(|k| {
        ends.contains_key(k)
            || k.contains(TURN_FAILED_AT)
            || k.contains(LOGIN_AT_BOOT)
            || k.ends_with(OLD_LOGIN)
            || over(*green.entry(k.clone()).or_insert(now))
    });
    // One back too soon to be news, which takes no second look to note. It is sent only when its
    // reminder is due. The agent's daemon woke it for a dark peer itself.
    let dark = format!("{target} peers: {PEER_DARK}");
    fresh.retain(|(k, m, l)| {
        let Some(&since) = green.get(k).filter(|_| told.contains_key(k)) else {
            return true;
        };
        if *k != dark && (l.about_messages || over(since)) {
            return true;
        }
        green.remove(k);
        *reds.entry(k.clone()).or_insert(1) += 1;
        let due = *k != dark && reminder_due(l, at[k], now);
        // Later than the second look, so that a run that read a green before it clears nothing.
        back.insert(k.clone(), now_ms());
        if *k == dark {
            at.insert(k.clone(), now_ms());
        }
        told.insert(k.clone(), format!("{} {}: {}", m.agent, l.area, l.says));
        probed.insert(k.clone(), run.probe || probed.get(k) == Some(&true));
        due
    });
    let (green, reds, back) = (green, reds, back);
    // Red both times, though a fault may word itself anew. A first look that got no report
    // (`doctor`) can't say which of these it would have seen.
    fresh.retain(|(_, m, l)| {
        let mut seen = was_red.iter().filter(|(was, _)| was == *m);
        seen.any(|(_, problem)| problem == confirmation(l) || no_report(m, problem))
    });
    // Only a peer's doctor is common to the copies. A local fault can need the same
    // repair on each machine, and a failed ssh check says something about this machine.
    let peer = |m: &Member, l: &Line| m.ssh.is_some() && m.agent != target && l.area != "doctor";
    let warning = |m: &Member, l: &Line| {
        let problem = peers::problem(&l.area, l.problem.as_deref(), &l.says);
        peers::warning_id(&m.agent, &problem)
    };
    let mut reads = peers::FleetReads::load(&own);
    let mut heard = peers::heard_warnings(&own, now_ms());
    let mut local_read = true;
    if fresh.iter().any(|(_, m, l)| peer(m, l)) {
        let db = ouro_arc::bundle_db_path(&own);
        local_read = ouro_arc::ArcStore::open_for_status(&db)
            .and_then(|store| match store {
                Some(store) => peers::include_local(&mut heard, &store, now_ms()),
                None => Ok(()),
            })
            .is_ok();
    }
    fresh.retain(|(k, m, l)| {
        if !peer(m, l) {
            return true;
        }
        if l.problem.as_deref() == Some(ouro_daemon::PLUGIN_CHECK)
            && reads.named_elsewhere(&m.agent, k, &heard, now)
        {
            return false;
        }
        let id = warning(m, l);
        let clear = if l.problem.as_deref().is_some_and(at_login) {
            reads.last_clear(&m.agent, &login_clearance(&m.agent))
        } else {
            reads.last_clear(&m.agent, k)
        };
        heard
            .get(&id)
            .is_none_or(|&at| Some(at) <= clear || reminder_due(l, at, now))
    });
    let restarted = run
        .booted_ms
        .filter(|&at| last_run.is_some_and(|last| at > ms(last)));
    // One elsewhere that can't be reached may be waiting for this Mac's network.
    let (starting, fresh): (Vec<_>, Vec<_>) = fresh
        .into_iter()
        .partition(|(_, m, l)| restarted.is_some() && (m.ssh.is_none() || l.area == "doctor"));
    let starting: Vec<String> = starting
        .iter()
        .map(|(_, m, l)| format!("{} {}", m.agent, l.area))
        .collect();
    unresolved.extend(retries.clone());
    let mark = |entry: &mut Value, k: &str, at: Option<&u64>| {
        // One told after it was green starts over.
        let anew = green.get(k).is_some_and(|green| at > Some(green));
        let marks = [
            ("green_ms", green.get(k).filter(|_| !anew)),
            ("reds", reds.get(k).filter(|_| !anew)),
            ("back_ms", back.get(k).filter(|back| Some(*back) > at)),
        ];
        let Some(entry) = entry.as_object_mut() else {
            return;
        };
        for (name, value) in marks {
            match value {
                Some(value) => entry.insert(name.into(), json!(value)),
                None => entry.remove(name),
            };
        }
    };
    let record = |told: &BTreeMap<String, String>,
                  at: &BTreeMap<String, u64>,
                  probed: &BTreeMap<String, bool>,
                  ends: &BTreeMap<String, (u64, Option<String>)>,
                  since: &BTreeMap<String, u64>,
                  retained: &BTreeMap<String, Value>,
                  pending: &BTreeMap<String, Value>,
                  completed: bool|
     -> std::io::Result<()> {
        let mut kept: BTreeMap<&str, Value> = told
            .iter()
            .map(|(k, says)| {
                let mut entry = pending
                    .get(k)
                    .or_else(|| retained.get(k))
                    .cloned()
                    .unwrap_or_else(
                        || json!({"says": says, "at_ms": at.get(k), "probe": probed.get(k)}),
                    );
                if let Some((date, quiet)) = ends.get(k) {
                    entry["ends_ms"] = json!(date);
                    entry["quiet"] = json!(quiet);
                }
                if entry.get("peer_turn").is_none()
                    && let Some(Some(previous)) = turns.get(k)
                {
                    entry["peer_turn"] = previous.clone();
                }
                if let Some(first) = since.get(k) {
                    entry["since_ms"] = json!(first);
                }
                mark(&mut entry, k, at.get(k));
                (k.as_str(), entry)
            })
            .collect();
        if adopting {
            kept.insert(DOCTOR_META, json!({"adopted_home":true}));
        }
        let bytes = serde_json::to_vec_pretty(&kept).map_err(std::io::Error::other)?;
        peers::write_doctor_said(
            &own,
            &bytes,
            (!completed).then_some(recorded_at.unwrap_or(std::time::UNIX_EPOCH)),
        )
    };
    // Its own watch on these agents needn't read them again, once this run has told what it read.
    let mut record_peers = || {
        let read = results
            .iter()
            .filter(|(m, lines)| m.ssh.is_some() && lines.iter().any(|l| l.area == "lanes"));
        let (mut agents, mut unsettled) = (Vec::new(), Vec::new());
        for (m, lines) in read {
            if lines.iter().any(left_alone) {
                unsettled.push(m.agent.as_str());
            } else {
                agents.push(m.agent.as_str());
            }
            if m.agent != target {
                let login = login_clearance(&m.agent);
                let red = lines
                    .iter()
                    .filter(|l| !l.ok || left_alone(l) || l.unread && l.problem.is_some())
                    .filter(|l| !l.problem.as_deref().is_some_and(at_login))
                    .map(|l| key(&m.agent, l))
                    .chain(unread(&login, results).then_some(login));
                let missing = lines
                    .iter()
                    .filter(|l| l.unread && (!l.ok || left_alone(l) || l.problem.is_none()))
                    .map(|l| peers::unread_scope(&l.area, l.problem.as_deref(), l.ok))
                    .chain(lines.iter().flat_map(|l| l.unasked.clone()));
                reads.observe(&m.agent, run.read_ms, red, missing, |k| unread(k, results));
            }
        }
        if agents.is_empty() && unsettled.is_empty() {
            return true;
        }
        let now = now_ms();
        reads.save(&own).is_ok()
            && peers::told(&own, &agents, now).is_ok()
            && peers::told_but_settling(&own, &unsettled, now).is_ok()
    };
    let record_probe = || {
        if settling.iter().any(|(m, _)| *m == own_member) {
            // So the daemon's own run comes soon, and tells what is still red.
            match std::fs::remove_file(peers::doctor_probed(&own)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            }
        } else if run.probe
            && results
                .iter()
                .any(|(m, lines)| m == own_member && lines.iter().any(|l| l.probed))
        {
            std::fs::write(peers::doctor_probed(&own), now_ms().to_string())
        } else {
            Ok(())
        }
    };
    let _telling = match peers::lock_doctor_said(&own) {
        Ok(guard) => guard,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            return json!({"agent":target,"sent":false,"recorded":false,"telling":true,
                "error":"another doctor is delivering notices; the next run checks what remains"});
        }
        Err(error) => {
            return receipt_failed(
                target,
                &fresh,
                &left,
                &format!("cannot lock doctor notice state: {error}"),
                run.no_shell.as_deref(),
                send,
            );
        }
    };
    let mut finish = || {
        let peers_recorded = record_peers();
        record_probe().map_err(|error| format!("cannot record completed doctor probe: {error}"))?;
        if peers_recorded && local_read {
            Ok(())
        } else {
            Err("cannot read or record completed peer doctor warnings".to_string())
        }
    };
    // Another run told the agent while this one read: the next one looks at what is left.
    if modified(&path) != recorded_at || std::fs::read(&path).ok() != recorded_bytes {
        return json!({"agent": target, "sent": false, "new_red": fresh.len(),
            "cleared": cleared.len(), "told_meanwhile": true});
    }
    if let Some(error) = receipt_error {
        return receipt_failed(target, &fresh, &left, &error, run.no_shell.as_deref(), send);
    }
    if fresh.is_empty()
        && cleared.is_empty()
        && starting.is_empty()
        && repaired.is_empty()
        && retries.is_empty()
    {
        let recorded = record(
            &told,
            &at,
            &probed,
            &ends,
            &since,
            &unresolved,
            &BTreeMap::new(),
            gap_error.is_none(),
        );
        if let Err(error) = &recorded {
            gap_error = Some(format!("cannot save doctor notice state: {error}"));
        }
        if gap_error.is_none()
            && let Err(error) = finish()
        {
            gap_error = Some(error);
        }
        return json!({"agent": target, "sent": false, "new_red": 0, "cleared": 0,
            "settling": waiting_to_settle, "recorded": recorded.is_ok() && gap_error.is_none(), "error":gap_error});
    }
    let waiting = starting.len();
    let restart = restarted.filter(|_| waiting > 0).map(|at| (at, starting));
    let whole = match results.as_slice() {
        [(m, _)] => format!(
            "`ouro-v2 doctor --agent {}`",
            ouro_core::ouro_cli::shell_word(&m.agent)
        ),
        _ => "`ouro-v2 doctor --all`".into(),
    };
    let held: Vec<&String> = told
        .keys()
        .filter(|k| !cleared.contains(k) && !green.contains_key(*k))
        .collect();
    let gone: Vec<String> = cleared
        .iter()
        .map(|k| {
            let since = since.get(k).copied();
            let noted = at[k].max(seen_back(&back, k));
            cleared_line(k, &told[k], since, noted, reds.get(k), results, &held)
        })
        .collect();
    let earlier: BTreeMap<String, String> = told
        .keys()
        .map(|k| {
            let says = match (green.get(k), reds.get(k)) {
                (Some(&since), _) => format!(
                    "red again after it was green at {}, ",
                    ouro_arc::format_iso8601_utc(since)
                ),
                (None, Some(n)) => {
                    let first = since.get(k).map_or_else(String::new, |&since| {
                        format!(" since {}", ouro_arc::format_iso8601_utc(since))
                    });
                    format!("red {n} times{first}, ")
                }
                (None, None) => "still red, ".into(),
            };
            (k.clone(), says)
        })
        .collect();
    // A gap's journaled payload cannot grow when another alert joins a retry.
    let other: Vec<_> = fresh
        .iter()
        .filter(|(key, _, _)| peers::gap_source(key).is_none())
        .cloned()
        .collect();
    let mut batches = Vec::new();
    if !other.is_empty() || !cleared.is_empty() || !repaired.is_empty() || restart.is_some() {
        batches.push((other, None));
    }
    batches.extend(
        fresh
            .iter()
            .filter(|(key, _, _)| peers::gap_source(key).is_some())
            .map(|gap| (vec![gap.clone()], None)),
    );
    batches.extend(
        retries
            .iter()
            .filter(|(retry, _)| {
                !results.iter().any(|(member, lines)| {
                    lines
                        .iter()
                        .any(|line| !line.ok && key(&member.agent, line) == **retry)
                })
            })
            .map(|retry| (Vec::new(), Some(retry))),
    );
    let mut next = told;
    let mut errors: Vec<String> = gap_error.into_iter().collect();
    // What came and went stays noted when the notice fails.
    let mut seen = kept.clone();
    for k in next.keys().filter(|k| green.get(*k) != was_green.get(*k)) {
        let entry = seen.entry(k.clone()).or_default();
        if !entry.is_object() {
            *entry = json!({});
        }
        entry["says"] = json!(next[k]);
        entry["at_ms"] = json!(at.get(k));
        entry["probe"] = json!(probed.get(k));
        mark(entry, k, at.get(k));
    }
    if seen != kept {
        let noted = serde_json::to_vec_pretty(&seen)
            .map_err(std::io::Error::other)
            .and_then(|bytes| {
                let as_old = recorded_at.unwrap_or(std::time::UNIX_EPOCH);
                peers::write_doctor_said(&own, &bytes, Some(as_old))
            });
        if let Err(error) = noted {
            errors.push(format!("cannot save doctor notice state: {error}"));
        }
    }
    let mut sent = 0;
    let mut pending_written = false;
    for (batch, retry) in batches {
        let gap = retry.map(|(key, _)| key).or_else(|| {
            batch
                .first()
                .filter(|(key, _, _)| peers::gap_source(key).is_some())
                .map(|(key, _, _)| key)
        });
        let has_gap = gap.is_some();
        let batch_cleared = if has_gap { &[][..] } else { cleared.as_slice() };
        let batch_gone = if has_gap { &[][..] } else { gone.as_slice() };
        let batch_repaired = if has_gap {
            &[][..]
        } else {
            repaired.as_slice()
        };
        let text = gap
            .and_then(|key| retries.get(key))
            .and_then(|receipt| receipt["message"].as_str())
            .map(str::to_string)
            .unwrap_or_else(|| {
                message(
                    &batch,
                    batch_gone,
                    batch_repaired,
                    &earlier,
                    if has_gap { None } else { restart.clone() },
                    &left,
                    &whole,
                    run.no_shell.as_deref(),
                )
            });
        let now = now_ms();
        let inbound = if let Some(key) = gap {
            match gap_inbound(&own, key, &text, retries.get(key)) {
                Ok(key) => key,
                Err(error) => {
                    errors.push(error);
                    continue;
                }
            }
        } else {
            format!("doctor:{now}-{}", random_hex(&OsRng, 6))
        };
        let mut candidate = next.clone();
        let mut candidate_at = at.clone();
        let mut candidate_since = since.clone();
        let mut candidate_probed = probed.clone();
        let mut candidate_ends = ends.clone();
        for key in batch_cleared {
            candidate.remove(key);
        }
        let mut pending = BTreeMap::new();
        for (key, member, line) in &batch {
            if let Some(check) = supersedes(key, line) {
                candidate.remove(check);
            }
            let says = retries
                .get(key)
                .and_then(|receipt| receipt["says"].as_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{} {}: {}", member.agent, line.area, line.says));
            // A gap's first send may fail and be retried, and its end isn't told.
            if !has_gap && (!candidate.contains_key(key) || green.contains_key(key)) {
                candidate_since.insert(key.clone(), now);
            }
            candidate.insert(key.clone(), says);
            candidate_at.insert(key.clone(), now);
            candidate_probed.insert(
                key.clone(),
                run.probe || candidate_probed.get(key) == Some(&true),
            );
            if let Some(date) = line.ends_ms {
                candidate_ends.insert(key.clone(), (date, None));
            }
            if has_gap || peer(member, line) {
                let mut receipt = json!({"says":candidate[key],"at_ms":now,
                    "probe":candidate_probed[key]});
                if has_gap {
                    receipt["pending"] = json!(true);
                    receipt["inbound_key"] = json!(inbound);
                    receipt["message"] = json!(text);
                }
                if peer(member, line) {
                    receipt["peer_turn"] = json!(inbound);
                }
                pending.insert(key.clone(), receipt);
            }
        }
        if let Some((key, receipt)) = retry {
            let Some(says) = receipt["says"].as_str() else {
                errors.push("saved missed-events notice has no original description".into());
                continue;
            };
            candidate.insert(key.clone(), says.to_string());
            candidate_at.insert(key.clone(), now);
            let probe = run.probe || receipt["probe"] != false;
            candidate_probed.insert(key.clone(), probe);
            let mut receipt = receipt.clone();
            receipt["at_ms"] = json!(now);
            receipt["probe"] = json!(probe);
            receipt["inbound_key"] = json!(inbound);
            if receipt.get("peer_turn").is_some() {
                receipt["peer_turn"] = json!(inbound);
            }
            pending.insert(key.clone(), receipt);
        }
        let before = std::fs::read(&path).ok();
        let before_at = modified(&path);
        let written = match record(
            &candidate,
            &candidate_at,
            &candidate_probed,
            &candidate_ends,
            &candidate_since,
            &unresolved,
            &pending,
            false,
        ) {
            Ok(()) => true,
            Err(error) => {
                errors.push(format!("cannot save doctor notice state: {error}"));
                false
            }
        };
        if has_gap && !written {
            continue;
        }
        if let Err(error) = send(&text, &inbound) {
            errors.push(error);
            if has_gap {
                pending_written = true;
                unresolved.extend(pending);
                next = candidate;
                at = candidate_at;
                probed = candidate_probed;
                ends = candidate_ends;
                since = candidate_since;
            } else if written {
                let restored = match (before, before_at) {
                    (Some(bytes), Some(at)) => peers::write_doctor_said(&own, &bytes, Some(at)),
                    _ => std::fs::remove_file(&path),
                };
                if let Err(error) = restored {
                    errors.push(format!("cannot restore doctor notice state: {error}"));
                }
            }
            continue;
        }
        sent += 1;
        unresolved.extend(pending);
        next = candidate;
        at = candidate_at;
        probed = candidate_probed;
        ends = candidate_ends;
        since = candidate_since;
    }
    let saved = if sent == 0 && !pending_written && !errors.is_empty() {
        Ok(())
    } else {
        record(
            &next,
            &at,
            &probed,
            &ends,
            &since,
            &unresolved,
            &BTreeMap::new(),
            errors.is_empty(),
        )
    };
    if let Err(error) = &saved {
        errors.push(format!("cannot confirm doctor notice state: {error}"));
    }
    if errors.is_empty()
        && let Err(error) = finish()
    {
        errors.push(error);
    }
    errors.dedup();
    let complete = errors.is_empty();
    json!({"agent": target, "sent": sent > 0, "new_red": fresh.len(), "cleared": cleared.len(),
        "starting": waiting, "settling": waiting_to_settle, "recorded": complete && saved.is_ok(),
        "error":(!complete).then(||if sent == 0 { errors.join("; ") }
            else {format!("{sent} notice deliveries accepted; {}", errors.join("; "))})})
}

pub(crate) fn ms(at: SystemTime) -> u64 {
    at.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn now_ms() -> u64 {
    ms(SystemTime::now())
}

fn gap_inbound(
    root: &Path,
    gap: &str,
    text: &str,
    previous: Option<&Value>,
) -> Result<String, String> {
    let content = format!("{gap}\0{text}");
    let base = match previous {
        Some(receipt) => {
            let hash = receipt["inbound_key"]
                .as_str()
                .and_then(|key| key.strip_prefix("doctor-gap:"))
                .and_then(|key| key.split(':').next())
                .filter(|hash| {
                    !hash.is_empty() && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .ok_or("invalid saved doctor delivery key")?;
            format!("doctor-gap:{hash}")
        }
        None => format!("doctor-gap:{:x}", Sha256::digest(content.as_bytes())),
    };
    let db = ouro_arc::bundle_db_path(root);
    if !db.exists() {
        return Ok(base);
    }
    let sql = format!(
        "SELECT COUNT(*) AS abandoned FROM turn_attempts t \
         JOIN inbound_journal j ON j.idempotency_key = t.inbound_key \
         WHERE (t.status = 'abandoned' OR (t.status = 'completed' AND t.last_error IS NOT NULL)) \
         AND NOT {} AND (t.inbound_key = '{base}' OR t.inbound_key LIKE '{base}:%')",
        ouro_arc::HAS_STEPPED
    );
    let found = ouro_arc::query_readonly_sql(&db, &sql, Default::default())
        .map_err(|error| format!("cannot read doctor delivery attempts: {error}"))?;
    let generation = found
        .rows
        .first()
        .and_then(|row| row.get("abandoned"))
        .and_then(Value::as_u64)
        .ok_or("cannot read doctor delivery attempt count")?;
    Ok(if generation == 0 {
        base
    } else {
        format!("{base}:{generation}")
    })
}

/// Posts `text` to `target`'s running daemon as a turn in its `mcp:local:doctor` conversation.
pub(crate) fn send(
    target: &str,
    members: &[Member],
    home: &Path,
    text: &str,
    key: &str,
) -> Result<(), String> {
    let root = target_of(target, members)?.local_root(Some(home));
    let client = match Reached::look(&root, ControlClient::DEFAULT_READ_TIMEOUT) {
        Reached::Live(_, client) => client,
        Reached::Silent(_, why) => return Err(format!("{target} can't be told yet: {why}")),
        Reached::Gone => return Err(format!("{target}'s daemon isn't running")),
    };
    // The message would wait too, and each run would leave another. The next run after tells it.
    let waits = client.status()?["credential_waits"].take();
    if waits.as_array().is_some_and(|w| !w.is_empty()) {
        return Err(format!("{target} waits for a working credential itself"));
    }
    client
        .post_message(
            "mcp:local:doctor",
            &json!({
                "message": text,
                "lane": "outward",
                "inbound_key": key,
                "transport": "mcp",
            }),
        )
        .and_then(|report| notice_result(target, &report))
        .or_else(|error| arrived(&root, key).then_some(()).ok_or(error))
}

fn notice_result(target: &str, report: &Value) -> Result<(), String> {
    if report["status"] == "abandoned" {
        Err(format!(
            "{target}'s doctor notice was abandoned; the next doctor run retries it"
        ))
    } else {
        Ok(())
    }
}

/// Whether the agent holds the message sent as `key` though no reply came back: a daemon that
/// stops while it answers runs the turn again when it starts.
fn arrived(root: &Path, key: &str) -> bool {
    if key.starts_with("doctor-gap:") {
        return peers::gap_delivery(root, &json!({"pending":true,"inbound_key":key}))
            .is_ok_and(|state| state != peers::GapDelivery::Missing);
    }
    let key = key.replace('\'', "''");
    let sql = format!(
        "SELECT 1 FROM turn_attempts WHERE inbound_key = '{key}' \
         AND status <> 'abandoned' AND last_error IS NULL"
    );
    ouro_arc::query_readonly_sql(&ouro_arc::bundle_db_path(root), &sql, Default::default())
        .is_ok_and(|found| !found.rows.is_empty())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Where what slugger was told is kept, with this as its home.
    fn said(home: &Path) -> PathBuf {
        peers::doctor_said(&member("slugger").local_root(Some(home)))
    }

    fn member(agent: &str) -> Member {
        Member {
            agent: agent.into(),
            ssh: None,
            bundle: None,
            binary: None,
            v1: false,
            owners: Value::Null,
        }
    }

    fn line(area: &str, ok: bool, says: &str) -> Line {
        Line {
            area: area.into(),
            ok,
            says: says.into(),
            fix: (!ok).then(|| "answer the person".into()),
            actor: (!ok).then(|| "agent-runnable".into()),
            ..Line::default()
        }
    }

    #[test]
    fn a_red_line_is_told_once_through_its_streak_and_its_clearing_is_told() {
        let run = |says: &str, red: bool| {
            vec![(
                member("slugger"),
                vec![
                    line("imessage", !red, says),
                    line("lanes", true, "all answered"),
                ],
            )]
        };
        let mut told = BTreeMap::new();

        let first = run("latest message 12 min ago, no reply", true);
        let (fresh, cleared) = news(&first, &told);
        assert_eq!(fresh.len(), 1);
        assert!(cleared.is_empty());
        assert_eq!(
            message(
                &fresh,
                &cleared,
                &[],
                &told,
                None,
                &[],
                "`ouro-v2 doctor --all`",
                None
            ),
            "Doctor: 1 red line(s) for you. Reminders after 6 hours skip fixes that need a person or have an open owner. You'll hear once a line has stayed green for 3 hours. One that is red again sooner for the same problem is counted until the next reminder, unless it is about messages.\n\
             - slugger imessage: latest message 12 min ago, no reply. Fix (agent-runnable): answer the person\n\
             The whole picture: `ouro-v2 doctor --all`."
        );
        told.insert(
            fresh[0].0.clone(),
            "slugger imessage: latest message 12 min ago, no reply".into(),
        );

        // Fifteen minutes on, the same problem with a bigger number is not news.
        let later = run("latest message 27 min ago, no reply", true);
        let (fresh, cleared) = news(&later, &told);
        assert!(fresh.is_empty() && cleared.is_empty());

        // Nor is its age reaching the next unit.
        let hours = run("latest message 2 h ago, no reply", true);
        let (fresh, cleared) = news(&hours, &told);
        assert!(fresh.is_empty() && cleared.is_empty());

        // Green again: it cleared.
        let green = run("connected", false);
        let (fresh, cleared) = news(&green, &told);
        assert!(fresh.is_empty());
        assert_eq!(cleared, [told.keys().next().unwrap().clone()]);
    }

    #[test]
    fn a_message_cut_off_by_a_restart_was_told_and_one_that_failed_was_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
        let took = |key: &str| {
            let event = ouro_arc::InboundEvent {
                transport: "mcp",
                idempotency_key: key,
                payload: &json!({"session": "mcp:local:doctor"}),
            };
            store.record_inbound(&event, 1).unwrap();
            store.begin_turn(key, 3, 1).unwrap();
        };
        took("doctor:1");
        took("doctor:2");
        store.fail_turn("doctor:2", "no model", 3).unwrap();
        assert!(arrived(dir.path(), "doctor:1"));
        assert!(!arrived(dir.path(), "doctor:2"));
        assert!(!arrived(dir.path(), "doctor:3"), "it never got there");
    }

    #[test]
    fn of_an_agent_elsewhere_only_what_a_peer_can_act_on_is_told() {
        let known = Line {
            actor: Some("human-choice".into()),
            ..line("copies", false, "one copy")
        };
        let lines = vec![
            known,
            line("work", false, "a turn failed"),
            line("teams", false, "no reply"),
        ];
        let told = |ssh: Option<&str>| -> Vec<String> {
            let m = Member {
                ssh: ssh.map(String::from),
                ..member("ouroboros")
            };
            let results = vec![(m, lines.clone())];
            let (fresh, _) = news(&results, &BTreeMap::new());
            fresh.iter().map(|(_, _, l)| l.area.clone()).collect()
        };
        assert_eq!(told(Some("aris-mac-mini")), ["teams"]);
        assert_eq!(told(None), ["copies", "work", "teams"]);
    }

    #[test]
    fn a_failed_turn_is_news_when_another_fails_not_when_it_ages_or_the_count_drops() {
        let keys = |started: u64, message: &str, main: &str| -> Vec<String> {
            let data = json!({
                "diagnostics": [{"severity": "warning", "code": "turn_failed_recently",
                    "message": message, "repair": "fix it", "actor": "agent-runnable"}],
                "self_healing": {"failed_turns": {"latest_started_ms": started}},
                "build": {"ok": false, "says": format!("daemon runs a81c7d826, {main}"),
                    "fix": format!("install main {main}: update")},
            });
            crate::doctor_report::lines(&data)
                .iter()
                .filter(|l| matches!(l.area.as_str(), "work" | "build"))
                .map(|l| key("slugger", l))
                .collect()
        };
        let first = keys(
            7,
            "2 turn(s) failed; the latest 64 min ago: the provider refused the model",
            "9c564ab06",
        );
        assert_eq!(
            first,
            [
                "slugger work: turn failed at 7",
                "slugger build: install main update"
            ]
        );
        let aged = keys(
            7,
            "1 turn(s) failed; the latest 2 h ago: the provider refused the model",
            "5213fbf66",
        );
        assert_eq!(aged, first);
        let another = keys(
            9,
            "2 turn(s) failed; the latest 1 min ago: the provider refused the model",
            "5213fbf66",
        );
        assert_ne!(another[0], first[0]);
    }

    #[test]
    fn a_machine_waited_for_is_told_once_while_its_watches_expire() {
        let key_of = |message: &str| {
            let data = json!({"diagnostics": [{"severity": "error", "code": "waiting_for_machine",
                "message": message, "repair": "Reconnect it.", "actor": "human-choice"}]});
            let lines = crate::doctor_report::lines(&data);
            let line = lines.iter().find(|l| l.area == "work").unwrap();
            assert!(!line.ok);
            key("slugger", line)
        };
        let both = key_of("Waiting for mini: watch `a`: report a; watch `b`: report b");
        assert_eq!(key_of("Waiting for mini: watch `b`: report b"), both);
        assert_ne!(key_of("Waiting for studio: watch `b`: report b"), both);
    }

    #[test]
    fn each_model_that_goes_red_and_recovers_is_told_and_cleared_once() {
        let run = |models: &[(&str, &str, &str)]| {
            let found: Vec<Value> = models
                .iter()
                .map(|(model, code, why)| {
                    json!({"severity": "error", "code": code, "repair": "r",
                        "actor": "agent-runnable",
                        "message": format!("the `outward` lane's fallback model `{model}` {why}")})
                })
                .collect();
            let lines = crate::doctor_report::lines(&json!({"diagnostics": found, "lanes": {}}));
            let lanes = lines.into_iter().filter(|l| l.area == "lanes").collect();
            vec![(member("slugger"), lanes)]
        };
        let (gpt, sonnet) = ("copilot/gpt-6.1", "copilot/claude-5.5");
        let (silent, busy) = ("lane_model_unanswered", "lane_model_busy");
        let mut told = BTreeMap::new();

        let both = run(&[
            (gpt, silent, "didn't answer"),
            (sonnet, silent, "didn't answer"),
        ]);
        let (fresh, _) = news(&both, &told);
        for (k, _, l) in &fresh {
            told.insert(k.clone(), l.says.clone());
        }
        assert_eq!(told.len(), 2, "{told:?}");

        // Another reason is the same problem, and one model recovering clears only that model.
        let one = run(&[(gpt, busy, "turned a one-line request away")]);
        let (fresh, cleared) = news(&one, &told);
        assert!(fresh.is_empty(), "{fresh:?}");
        assert_eq!(cleared.len(), 1);
        assert!(told.remove(&cleared[0]).unwrap().contains(sonnet));

        let none = run(&[]);
        let (fresh, cleared) = news(&none, &told);
        assert!(fresh.is_empty());
        assert_eq!(cleared.len(), 1);
        assert!(told[&cleared[0]].contains(gpt));
    }

    #[test]
    fn a_machine_that_reaches_no_model_is_told_once_and_clears_no_model_told_before() {
        let run = |code: &str, message: &str| {
            let data = json!({"lanes": {}, "diagnostics": [{"severity": "error", "code": code,
                "message": message, "repair": "r", "actor": "agent-runnable"}]});
            vec![(member("slugger"), crate::doctor_report::lines(&data))]
        };
        let none = ouro_daemon::providers::NONE_REACHED;
        let mut told = BTreeMap::new();
        let mut look = |results: Read| {
            let (fresh, cleared) = news(&results, &told);
            let fresh: Vec<_> = fresh
                .into_iter()
                .map(|(k, _, l)| (k, l.says.clone()))
                .collect();
            let count = (fresh.len(), cleared.len());
            told.retain(|k, _| !cleared.contains(k));
            told.extend(fresh);
            count
        };
        let one = || {
            run(
                "lane_model_unanswered",
                "the `outward` lane's model `p/a` didn't answer",
            )
        };
        assert_eq!(look(one()), (1, 0));
        assert_eq!(look(run(none, "couldn't reach any: `p/a`, `q/b`")), (1, 0));
        assert_eq!(look(run(none, "couldn't reach any: `p/a`, `q/c`")), (0, 0));
        // Back on the network, only the model that is still silent is left.
        assert_eq!(look(one()), (0, 1));
    }

    #[test]
    fn a_cleared_line_says_when_it_was_red_and_marks_its_old_words() {
        let runs = runs();
        let says = "1 turn(s) failed in the last 24 h; the latest 5 min ago";
        let mut failed = line("work", false, says);
        failed.problem = Some("turn_failed imessage:1".into());
        let lanes = line("lanes", true, "ok");
        let red = vec![(member("slugger"), vec![lanes.clone(), failed])];
        let work = line("work", true, "nothing stuck");
        let green = vec![(member("slugger"), vec![lanes, work])];
        let path = said(runs.home.path());
        // Makes what was told `ms` older, and answers when that was.
        let age = |ms: u64| {
            let mut kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let told = kept.as_object_mut().unwrap().values_mut().next().unwrap();
            for key in ["at_ms", "since_ms"] {
                if let Some(at) = told[key].as_u64() {
                    told[key] = json!(at - ms);
                }
            }
            let at = told["at_ms"].as_u64().unwrap();
            std::fs::write(&path, kept.to_string()).unwrap();
            ouro_arc::format_iso8601_utc(at)
        };
        let hour = 3_600_000;

        assert_eq!(runs.run(None, &red, &red)["new_red"], 1);
        let since = age(3 * hour);
        assert_eq!(settled(&runs, &green)["cleared"], 1);
        assert_eq!(
            runs.sent.borrow()[1],
            format!(
                "Doctor: no longer listed as red:\n\
                 - slugger work: green now. You were first told at {since}. It said then: {says}\n\
                 The whole picture: `ouro-v2 doctor --agent slugger`."
            )
        );

        // A reminder is newer than the start, and its words are from the reminder.
        assert_eq!(runs.run(None, &red, &red)["new_red"], 1);
        let since = age(7 * hour);
        assert_eq!(runs.run(None, &red, &red)["new_red"], 1);
        let kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let at = kept.as_object().unwrap().values().next().unwrap()["at_ms"].clone();
        let at = ouro_arc::format_iso8601_utc(at.as_u64().unwrap());
        assert_eq!(settled(&runs, &green)["cleared"], 1);
        let sent = runs.sent.borrow();
        let line = format!(
            "- slugger work: green now. You were first told at {since}. It said at {at}: {says}\n"
        );
        assert!(sent[4].contains(&line), "{}", sent[4]);
    }

    /// It kept only the time of its last reminder, which isn't when the trouble began.
    #[test]
    fn a_line_an_older_version_told_is_not_given_a_first_time() {
        let runs = runs();
        let lanes = line("lanes", true, "ok");
        let red = vec![(
            member("slugger"),
            vec![lanes.clone(), line("mail", false, "it is off")],
        )];
        let green = vec![(member("slugger"), vec![lanes, line("mail", true, "on")])];
        let path = said(runs.home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let kept = json!({"slugger mail: it is off": {"says": "slugger mail: it is off",
            "at_ms": 1_000, "probe": false}});
        std::fs::write(&path, kept.to_string()).unwrap();
        // A reminder by this version doesn't make one up either.
        assert_eq!(runs.run(None, &red, &red)["new_red"], 1);
        assert_eq!(settled(&runs, &green)["cleared"], 1);
        let sent = runs.sent.borrow();
        let says = "- slugger mail: green now. Doctor last noted it at ";
        assert!(sent[1].contains(says), "{}", sent[1]);
        assert!(!sent[1].contains("first told"), "{}", sent[1]);
    }

    /// The missed-events notice is sent and kept apart from the rest, and its failure keeps the rest.
    #[test]
    fn a_first_telling_is_kept_when_a_gap_notice_beside_it_fails() {
        let runs = runs();
        let mut gap = line("events", false, "dropped 3 events");
        gap.problem = Some("missed relayed events at 7".into());
        let read = |mail: Line| {
            vec![(
                member("slugger"),
                vec![line("lanes", true, "ok"), mail, gap.clone()],
            )]
        };
        let red = read(line("mail", false, "mail is off"));
        let did = tell(
            "slugger",
            &[member("slugger")],
            &mut red.clone(),
            runs.home.path(),
            Run {
                read_ms: now_ms(),
                ..Run::default()
            },
            &|_| red.clone(),
            &|text, _| {
                if text.contains("mail is off") {
                    Ok(())
                } else {
                    Err("synthetic gap failure".into())
                }
            },
        );
        assert_eq!(did["sent"], true);
        assert_eq!(did["recorded"], false);
        let green = read(line("mail", true, "mail works"));
        assert_eq!(settled(&runs, &green)["cleared"], 1);
        let sent = runs.sent.borrow();
        let says = "- slugger mail: green now. You were first told at ";
        let told = sent.iter().filter(|text| text.contains(says)).count();
        assert_eq!(told, 1, "{sent:?}");
    }

    #[test]
    fn a_cleared_service_with_a_colon_in_its_name_is_found() {
        let up = vec![(
            member("infra"),
            vec![
                line("site", false, "another service"),
                line("site: main", true, "answers"),
            ],
        )];
        let told =
            |key: &str, held: &[&String]| cleared_line(key, key, Some(0), 0, None, &up, held);
        let said = told("infra site: main: no answer", &[]);
        assert!(said.starts_with("infra site: main: green now. "), "{said}");
        assert!(said.ends_with("It said then: no answer"), "{said}");
        // Nor does one still told make the other unproven.
        let site = "infra site: another problem".to_string();
        let said = told("infra site: main: no answer", &[&site]);
        assert!(said.starts_with("infra site: main: green now. "), "{said}");
    }

    #[test]
    fn a_service_still_red_leaves_the_one_whose_name_starts_its_own_green() {
        let read = vec![(
            member("infra"),
            vec![
                line("site", true, "answers"),
                line("site: main", false, "no answer"),
            ],
        )];
        let held = "infra site: main: no answer".to_string();
        let key = "infra site: no answer";
        let said = cleared_line(key, key, Some(0), 0, None, &read, &[&held]);
        assert!(said.starts_with("infra site: green now. "), "{said}");
    }

    #[test]
    fn an_area_doctor_no_longer_lists_is_not_called_green() {
        let runs = runs();
        let lanes = line("lanes", true, "ok");
        let red = vec![(
            member("slugger"),
            vec![lanes.clone(), line("mcp", false, "`x` isn't running")],
        )];
        // No daemon runs, so nobody could be asked about its tool servers.
        let down = vec![(member("slugger"), vec![lanes])];
        assert_eq!(runs.run(None, &red, &red)["new_red"], 1);
        assert_eq!(settled(&runs, &down)["cleared"], 1);
        let sent = runs.sent.borrow();
        assert!(
            sent[1].contains("- slugger mcp: no longer listed. You were first told at "),
            "{}",
            sent[1]
        );
    }

    /// The login keychain's result can't be read, or isn't there at all, while it is still held as
    /// told.
    #[test]
    fn a_problem_that_ends_in_an_area_not_proven_green_is_not_called_green() {
        for unread in [true, false] {
            let runs = runs();
            let mut replaced = line("custody", false, "replaced at the last restart");
            replaced.problem = Some(format!("{LOGIN_AT_BOOT} 1"));
            let other = line("custody", false, "another finding");
            let read = |custody: Vec<Line>| {
                let mut lines = vec![line("lanes", true, "ok")];
                lines.extend(custody);
                vec![(member("slugger"), lines)]
            };
            let both = read(vec![replaced, other]);
            assert_eq!(runs.run(None, &both, &both)["new_red"], 2);
            let mut unknown = line("custody", true, "the last restart's result can't be read");
            unknown.problem = Some(LOGIN_AT_BOOT.into());
            unknown.unread = true;
            let left = read(if unread { vec![unknown] } else { vec![] });
            assert_eq!(settled(&runs, &left)["cleared"], 1);
            let sent = runs.sent.borrow();
            let says = "- slugger custody: no longer red for this, but not proven green. You were ";
            assert!(sent[1].contains(says), "{}", sent[1]);
            assert!(sent[1].contains(": another finding"), "{}", sent[1]);
        }
    }

    #[test]
    fn a_problem_that_ends_in_an_area_still_red_is_not_called_green() {
        let runs = runs();
        let failed = |at: &str| {
            let mut l = line("work", false, &format!("turn {at} failed"));
            l.problem = Some(format!("turn_failed {at}"));
            l
        };
        let read = |work: Vec<Line>| {
            let mut lines = vec![line("lanes", true, "ok")];
            lines.extend(work);
            vec![(member("slugger"), lines)]
        };
        let both = read(vec![failed("a"), failed("b")]);
        runs.run(None, &both, &both);
        let one = read(vec![failed("b")]);
        assert_eq!(settled(&runs, &one)["cleared"], 1);
        let green = read(vec![line("work", true, "nothing stuck")]);
        assert_eq!(settled(&runs, &green)["cleared"], 1);
        let sent = runs.sent.borrow();
        assert!(
            sent[1].contains(
                "- slugger work: still red, but no longer for this. You were first told at "
            ),
            "{}",
            sent[1]
        );
        assert!(sent[1].contains(": turn a failed"), "{}", sent[1]);
        assert!(
            sent[2].contains("- slugger work: green now. "),
            "{}",
            sent[2]
        );
    }

    #[test]
    fn a_problem_another_one_hides_is_not_called_over() {
        let read = |data: Value| {
            let mut lines = crate::doctor_report::lines(&data);
            lines.retain(|l| l.area == "teams" || l.area == "work");
            lines.push(line("lanes", true, "ok"));
            vec![(member("slugger"), lines)]
        };
        let sense = |code: &str, says: &str| {
            read(json!({"senses": [{"sense": "teams", "ok": false, "code": code, "says": says}]}))
        };
        let failed = |at: u64, says: &str| {
            read(
                json!({"self_healing": {"failed_turns": {"latest_started_ms": at}},
                "diagnostics": [{"severity": "warning", "code": "turn_failed_recently",
                    "message": says, "repair": "fix it", "actor": "agent-runnable"}]}),
            )
        };
        let waits =
            "the latest message came in 12 min ago and has no reply; no turn started for it";
        for (before, after) in [
            (
                sense("sense_message_unanswered", waits),
                sense("sense_disconnected", "not connected"),
            ),
            (failed(7, "1 turn(s) failed"), failed(9, "2 turn(s) failed")),
        ] {
            let runs = runs();
            assert_eq!(runs.run(None, &before, &before)["new_red"], 1);
            let did = runs.run(None, &after, &after);
            assert_eq!(did["new_red"], 1);
            if did["cleared"] == 0 {
                assert_eq!(turns(&runs, 3 * HOUR, &after), 1);
            }
            let sent = runs.sent.borrow();
            let last = sent.last().unwrap();
            assert!(
                last.contains("teams: still red, but no longer for this. ")
                    || last.contains("work: still red, but no longer for this. "),
                "{}",
                last
            );
            assert!(!last.contains("green now"), "{}", last);
        }
    }

    #[test]
    fn a_send_failure_that_changes_its_words_has_not_cleared() {
        let run = |says: &str| {
            let lines = crate::doctor_report::lines(&json!({"diagnostics": [
                {"severity": "warning", "code": "imessage_send_failing", "message": says}]}));
            vec![(member("slugger"), lines)]
        };
        let first = run("2 failures; last error: BlueBubbles HTTP 500");
        let told: BTreeMap<_, _> = news(&first, &BTreeMap::new())
            .0
            .into_iter()
            .map(|(k, _, l)| (k, l.says.clone()))
            .collect();
        assert_eq!(told.len(), 1, "{told:?}");
        let later = run("3 failures; last error: BlueBubbles request timed out");
        let (fresh, cleared) = news(&later, &told);
        assert!(fresh.is_empty() && cleared.is_empty());
    }

    #[test]
    fn a_model_no_longer_offered_is_told_once_however_many_lanes_and_ways_it_fails() {
        let gone = |lane: &str, model: &str, offers: &str| {
            json!({"severity": "error", "code": "model_not_offered", "repair": "r",
                "actor": "human-choice",
                "message": format!("the `{lane}` lane's model `{model}` is not offered by \
                    `copilot` at u, so every turn on it fails; it offers 1: {offers}")})
        };
        let run = |found: Vec<Value>| {
            let data = json!({"diagnostics": found, "lanes": {}});
            vec![(member("slugger"), crate::doctor_report::lines(&data))]
        };
        let first = run(vec![
            gone("outward", "gpt-6.1", "opus"),
            gone("inner", "gpt-6.1", "opus"),
            gone("outward", "claude-5.5", "opus"),
        ]);
        let (fresh, _) = news(&first, &BTreeMap::new());
        let told: BTreeMap<_, _> = fresh
            .into_iter()
            .map(|(k, _, l)| (k, l.says.clone()))
            .collect();
        assert_eq!(told.len(), 2, "{told:?}");

        let silent = json!({"severity": "error", "code": "lane_model_unanswered",
            "message": "the `outward` lane's model `copilot/gpt-6.1` didn't answer"});
        let later = run(vec![silent, gone("outward", "claude-5.5", "haiku")]);
        let (fresh, cleared) = news(&later, &told);
        assert!(
            fresh.is_empty() && cleared.is_empty(),
            "{fresh:?} {cleared:?}"
        );
    }

    #[test]
    fn what_could_not_be_read_has_not_cleared() {
        let told = BTreeMap::from([
            (
                "slugger imessage: imessage_send_failing".to_string(),
                "i".to_string(),
            ),
            ("slugger custody: copied".to_string(), "c".to_string()),
            ("infra site: down".to_string(), "s".to_string()),
        ]);
        let data = |reachable: bool| {
            json!({"lanes": {}, "senses": [{"sense": "imessage", "ok": true, "says": "connected"}],
                "self_healing": {"imessage_probe": {"reachable": reachable}}})
        };
        let infra = || (member(INFRA), vec![line("site", true, "answers")]);
        let cleared = |lines: Vec<Line>| {
            let results = vec![(member("slugger"), lines), infra()];
            news(&results, &told).1
        };
        // The sense is restarting: only what was read has cleared.
        assert_eq!(
            cleared(crate::doctor_report::lines(&data(false))),
            ["infra site: down", "slugger custody: copied"]
        );
        assert_eq!(cleared(crate::doctor_report::lines(&data(true))).len(), 3);
        // Its whole doctor gave no answer.
        let lost = vec![line("doctor", false, "couldn't reach slugger")];
        assert_eq!(cleared(lost), ["infra site: down"]);
        // Its doctor ran out of time after reading the lanes: the copied sign-in may still stand.
        let mut cut_short = crate::doctor_report::lines(&json!({"lanes": {}}));
        cut_short.push(line("doctor", false, "ran out of time"));
        assert_eq!(cleared(cut_short), ["infra site: down"]);
    }

    #[test]
    fn a_tool_server_is_told_once_across_an_unread_daemon_status() {
        let mut runs = runs();
        let read = |runtime: Value| {
            let mut data = runtime;
            data["lanes"] = json!({});
            vec![(member("slugger"), crate::doctor_report::lines(&data))]
        };
        let red = read(json!({"mcp": {"servers": [
            {"name": "web", "status": "failed", "error": "could not start"}
        ]}}));
        assert_eq!(runs.run(None, &red, &red)["new_red"], 1);
        let before = std::fs::read(said(runs.home.path())).unwrap();
        for status in [None, Some(json!({"status": "ok", "senses": []}))] {
            runs = Runs {
                home: runs.home,
                ..self::runs()
            };
            let mut data = json!({"mcp": {"unlisted": ["web"]}});
            crate::doctor_report::add_unasked(status.as_ref(), &[], &mut data);
            let down = read(data);
            let unavailable = runs.run(None, &down, &down);
            assert_eq!(unavailable["cleared"], 0);
            assert_eq!(unavailable["sent"], false);
            assert_eq!(std::fs::read(said(runs.home.path())).unwrap(), before);
            assert!(runs.sent.borrow().is_empty());
        }
        runs = Runs {
            home: runs.home,
            ..self::runs()
        };
        let back = runs.run(None, &red, &red);
        assert_eq!(back["new_red"], 0);
        assert_eq!(back["cleared"], 0);
        assert!(runs.sent.borrow().is_empty());

        runs = Runs {
            home: runs.home,
            ..self::runs()
        };
        let green = read(json!({"mcp": {"servers": [
            {"name": "web", "status": "connected"}
        ]}}));
        assert_eq!(runs.run(None, &green, &green)["cleared"], 1);
        assert_eq!(runs.sent.borrow().len(), 1);
        assert!(
            runs.sent.borrow()[0].contains("cleared"),
            "{:?}",
            runs.sent.borrow()
        );
        runs = Runs {
            home: runs.home,
            ..self::runs()
        };
        assert_eq!(runs.run(None, &green, &green)["sent"], false);
        assert!(runs.sent.borrow().is_empty());
    }

    #[test]
    fn unread_runtime_areas_keep_their_faults_without_hiding_other_recoveries() {
        let areas = ["mcp", "waiting", "turns", "macos", "desk"];
        let told = areas
            .into_iter()
            .chain(["lanes"])
            .map(|area| {
                let red = line(area, false, "broken");
                (key("slugger", &red), red.says)
            })
            .collect();
        let data = json!({"lanes": {}, "unread_areas": areas});
        let down = vec![(member("slugger"), crate::doctor_report::lines(&data))];
        let (fresh, cleared) = news(&down, &told);
        assert!(fresh.is_empty());
        assert_eq!(cleared, ["slugger lanes: broken"]);
    }

    #[test]
    fn nothing_new_sends_nothing_and_a_failed_send_records_nothing() {
        let home = tempfile::tempdir().unwrap();
        let members = vec![member("slugger")];
        let tell = |target: &str, ok: bool| {
            let mut found = vec![(member("slugger"), vec![line("imessage", ok, "no reply")])];
            let read = found.clone();
            let send = |text: &str, key: &str| send(target, &members, home.path(), text, key);
            super::tell(
                target,
                &members,
                &mut found,
                home.path(),
                Run::default(),
                &|_| read.clone(),
                &send,
            )
        };
        // No daemon runs for this bundle, so the red line can't be told, and stays untold.
        let did = tell("slugger", false);
        assert_eq!(did["sent"], json!(false));
        assert_eq!(did["error"], json!("slugger's daemon isn't running"));
        assert!(!said(home.path()).exists());
        let did = tell("ouroboros", false);
        assert_eq!(
            did["error"],
            json!("ouroboros isn't a v2 agent on this machine in the fleet")
        );
        assert_eq!(tell("slugger", true)["sent"], json!(false));
        assert_eq!(std::fs::read_to_string(said(home.path())).unwrap(), "{}");
    }

    /// Runs of the scheduled doctor over one home: what each found, what a second look found, and
    /// what was sent.
    struct Runs {
        home: tempfile::TempDir,
        sent: std::cell::RefCell<Vec<String>>,
        probe: std::cell::Cell<bool>,
        /// When the run began to read, if not just now.
        read_ms: std::cell::Cell<Option<u64>>,
        /// The agent's copies as this machine reads them.
        copies: std::cell::RefCell<Value>,
        /// Why the turn that hears it has no shell.
        no_shell: std::cell::RefCell<Option<String>>,
    }

    impl Runs {
        fn run(
            &self,
            booted_ms: Option<u64>,
            found: &[(Member, Vec<Line>)],
            then: &[(Member, Vec<Line>)],
        ) -> Value {
            let again = |doubted: &[Member]| {
                let asked = |m: &Member| doubted.contains(m);
                then.iter().filter(|(m, _)| asked(m)).cloned().collect()
            };
            let send = |text: &str, key: &str| {
                if key.starts_with("doctor-gap:") {
                    let root = member("slugger").local_root(Some(self.home.path()));
                    let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
                    store
                        .record_inbound(
                            &ouro_arc::InboundEvent {
                                transport: "mcp",
                                idempotency_key: key,
                                payload: &json!({"session":"mcp:local:doctor","message":text}),
                            },
                            now_ms(),
                        )
                        .unwrap();
                    store.begin_turn(key, 3, now_ms()).unwrap();
                    store.complete_turn(key).unwrap();
                }
                self.sent.borrow_mut().push(text.to_string());
                Ok(())
            };
            let members = [member("slugger")];
            let mut found = found.to_vec();
            tell(
                "slugger",
                &members,
                &mut found,
                self.home.path(),
                Run {
                    probe: self.probe.get(),
                    read_ms: self.read_ms.get().unwrap_or_else(now_ms),
                    booted_ms,
                    copies: self.copies.borrow().clone(),
                    no_shell: self.no_shell.borrow().clone(),
                },
                &again,
                &send,
            )
        }
    }

    const ENDS: &str = "slugger copilot: sign_in_ends github-copilot";

    /// The lanes answer, and the first Copilot sign-in ends at `ends_ms`.
    fn ending(ends_ms: u64) -> Vec<(Member, Vec<Line>)> {
        let mut end = line("copilot", false, "the sign-in ends");
        end.problem = Some(format!("{}github-copilot", peers::SIGN_IN_ENDS));
        end.actor = Some("agent-runnable".into());
        end.ends_ms = Some(ends_ms);
        vec![(member("slugger"), vec![line("lanes", true, "ok"), end])]
    }

    /// Makes everything told so far older by `by`.
    fn age(runs: &Runs, by: u64) {
        let path = said(runs.home.path());
        let mut kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for told in kept.as_object_mut().unwrap().values_mut() {
            for time in ["at_ms", "since_ms", "green_ms", "back_ms"] {
                if let Some(at) = told[time].as_u64() {
                    told[time] = json!(at - by);
                }
            }
        }
        std::fs::write(&path, kept.to_string()).unwrap();
    }

    const MINUTE: u64 = 60_000;
    const HOUR: u64 = 60 * MINUTE;

    /// The lanes answer, and `mail` is green, or red for `problem`.
    fn mail(problem: Option<&str>) -> Read {
        let mut mail = line("mail", problem.is_none(), problem.unwrap_or("connected"));
        mail.problem = problem.map(str::to_string);
        vec![(member("slugger"), vec![line("lanes", true, "ok"), mail])]
    }

    /// Runs over `found`, `later` after the run before, and answers how many turns that started.
    fn turns(runs: &Runs, later: u64, found: &Read) -> usize {
        if said(runs.home.path()).exists() {
            age(runs, later);
        }
        let before = runs.sent.borrow().len();
        runs.run(None, found, found);
        runs.sent.borrow().len() - before
    }

    /// Runs over `green`, which must call nothing over yet, and again once it has stayed so.
    fn settled(runs: &Runs, green: &Read) -> Value {
        let did = runs.run(None, green, green);
        assert_eq!(did["cleared"], 0);
        let path = said(runs.home.path());
        let mut kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for told in kept.as_object_mut().unwrap().values_mut() {
            if let Some(at) = told["green_ms"].as_u64() {
                told["green_ms"] = json!(at - STAYS_GREEN.as_millis() as u64);
            }
        }
        std::fs::write(&path, kept.to_string()).unwrap();
        runs.run(None, green, green)
    }

    #[test]
    fn one_that_needs_a_person_is_asked_for_once() {
        let runs = runs();
        let day = 24 * 60 * 60_000;
        let ends = now_ms() + 6 * day;
        let new_red = |ends: u64| runs.run(None, &ending(ends), &ending(ends))["new_red"].clone();
        assert_eq!(new_red(ends), 1);
        age(&runs, 2 * peers::SAY_AGAIN.as_millis() as u64);
        assert_eq!(new_red(ends), 0);
        // Worked out afresh at each look.
        assert_eq!(new_red(ends + 900), 0);
        // Its replacement ends too.
        assert_eq!(new_red(ends + day), 1);
        let green = vec![(member("slugger"), vec![line("lanes", true, "ok")])];
        assert_eq!(runs.run(None, &green, &green)["cleared"], 1);
        assert_eq!(runs.sent.borrow().len(), 3);
    }

    #[test]
    fn a_replaced_keychain_and_a_sign_in_that_ends_are_each_told_and_cleared_alone() {
        let runs = runs();
        runs.probe.set(true);
        let look = |lines: Vec<Line>| {
            let all = vec![(member("slugger"), lines)];
            let answer = runs.run(None, &all, &all);
            (answer["new_red"].clone(), answer["cleared"].clone())
        };
        let ends = now_ms() + 6 * 24 * 60 * 60_000;
        let lanes_and_end = || ending(ends).remove(0).1;
        let login = |ok: bool| {
            let mut login = line("custody", ok, "the login keychain at the last restart");
            login.problem = Some(match ok {
                true => LOGIN_AT_BOOT.into(),
                false => format!("{LOGIN_AT_BOOT} 1"),
            });
            login
        };
        let mut both = lanes_and_end();
        both.push(login(false));
        assert_eq!(look(both.clone()), (json!(2), json!(0)));
        age(&runs, 2 * peers::SAY_AGAIN.as_millis() as u64);
        assert_eq!(look(both), (json!(0), json!(0)));
        // The sign-in was replaced, and nothing says what the login did.
        assert_eq!(look(vec![line("lanes", true, "ok")]), (json!(0), json!(1)));
        // The login kept its keychain, and the next sign-in ends too.
        let mut kept = lanes_and_end();
        kept.push(login(true));
        assert_eq!(look(kept), (json!(1), json!(1)));
    }

    #[test]
    fn a_sign_in_that_two_copies_see_end_is_told_to_one_of_them() {
        let ends = now_ms() + 20 * 60 * 60_000;
        let copy = |machine: &str, here: bool, told: Value| json!({"machine": machine, "here": here, "alive": true, "ends_told": told});
        let copies = |here: &str, other: &str, told: Value| {
            json!([copy(here, true, json!([])), copy(other, false, told)])
        };
        let told = || json!([{"key": ENDS, "ends_ms": ends}]);
        let look = |runs: &Runs| runs.run(None, &ending(ends), &ending(ends))["sent"] == true;
        let (first, second) = (runs(), runs());
        *first.copies.borrow_mut() = copies("nora-one", "nora-two", json!([]));
        *second.copies.borrow_mut() = copies("nora-two", "nora-one", json!([]));
        let sent = (look(&first), look(&second));
        assert!(sent.0 != sent.1, "{sent:?}");
        let quiet = if sent.0 { &second } else { &first };
        // The one that was told says so in its note, so the other never asks.
        *quiet.copies.borrow_mut() = copies("nora-two", "nora-one", told());
        assert!(!look(quiet));
        *quiet.copies.borrow_mut() = Value::Null;
        age(quiet, 2 * peers::SAY_AGAIN.as_millis() as u64);
        assert!(!look(quiet));
        let kept: Value =
            serde_json::from_slice(&std::fs::read(said(quiet.home.path())).unwrap()).unwrap();
        assert_eq!(kept[ENDS]["quiet"], peers::ELSEWHERE);
        let green = vec![(member("slugger"), vec![line("lanes", true, "ok")])];
        assert_eq!(quiet.run(None, &green, &green)["sent"], false);
        assert_eq!(
            std::fs::read_to_string(said(quiet.home.path())).unwrap(),
            "{}"
        );
    }

    #[test]
    fn a_copy_tells_of_the_end_itself_when_the_one_before_it_never_does() {
        let runs = runs();
        let ends = now_ms() + 20 * 60 * 60_000;
        let look = || runs.run(None, &ending(ends), &ending(ends))["sent"] == true;
        // Whichever of the two machines is second in line.
        let pair = |here: &str, other: &str| json!([{"machine": here, "here": true, "alive": true}, {"machine": other, "here": false, "alive": true}]);
        let one = pair("nora-one", "nora-two");
        let held = copies::end_left_to_another(&one, ENDS, ends, false).is_some();
        *runs.copies.borrow_mut() = if held {
            one
        } else {
            pair("nora-two", "nora-one")
        };
        assert!(!look());
        assert!(!look());
        age(&runs, peers::READ_EVERY.as_millis() as u64);
        assert!(look());
        assert!(!look());
    }

    #[test]
    fn a_copy_that_went_down_as_it_was_told_of_the_end_is_not_left_to_ask() {
        let runs = runs();
        let ends = now_ms() + 20 * 60 * 60_000;
        let look = || runs.run(None, &ending(ends), &ending(ends))["sent"] == true;
        let copies = |alive: bool| {
            json!([{"machine": "nora-one", "here": true, "alive": true},
                {"machine": "nora-two", "here": false, "alive": alive,
                 "ends_told": [{"key": ENDS, "ends_ms": ends, "cut_off": !alive}]}])
        };
        *runs.copies.borrow_mut() = copies(true);
        assert!(!look());
        *runs.copies.borrow_mut() = copies(false);
        assert!(look());
        assert!(!look());
    }

    #[test]
    fn another_agents_sign_in_that_ends_is_left_to_that_agent() {
        let runs = runs();
        let ends = now_ms() + 20 * 60 * 60_000;
        let mut found = ending(ends);
        found[0].0 = member("kit");
        assert_eq!(runs.run(None, &found, &found)["sent"], false);
        assert_eq!(runs.run(None, &ending(ends), &ending(ends))["sent"], true);
    }

    #[test]
    fn fleet_shares_only_peer_turns_and_keeps_this_machines_own_diagnosis() {
        let first = runs();
        let red = vec![
            (member("slugger"), vec![line("mail", false, "down")]),
            (
                Member {
                    ssh: Some("box".into()),
                    ..member("other")
                },
                vec![line("lanes", true, "ok"), line("mail", false, "down")],
            ),
        ];
        assert_eq!(first.run(None, &red, &red)["new_red"], 2);
        assert_eq!(first.run(None, &red, &red)["sent"], false);
        let kept: Value =
            serde_json::from_slice(&std::fs::read(said(first.home.path())).unwrap()).unwrap();
        assert!(
            kept["other mail: down"]["peer_turn"]
                .as_str()
                .is_some_and(|k| k.starts_with("doctor:"))
        );
        assert!(kept["slugger mail: down"]["peer_turn"].is_null());

        let second = runs();
        let root = member("slugger").local_root(Some(second.home.path()));
        let events = root.join("state/events");
        std::fs::create_dir_all(&events).unwrap();
        let now = now_ms();
        let heard = json!({"read_ms":now, "warnings":{
            (peers::warning_id("other", "mail: down")):now,
            (peers::warning_id("slugger", "mail: down")):now
        }});
        std::fs::write(events.join("peer-doctor-heard.json"), heard.to_string()).unwrap();
        assert_eq!(second.run(None, &red, &red)["new_red"], 1);
        let sent = second.sent.borrow();
        assert!(sent[0].contains("slugger mail: down"));
        assert!(!sent[0].contains("other mail"));
        drop(sent);
        let stale = now - ouro_daemon::heart::copies::SILENT;
        let old = json!({"read_ms":stale, "warnings":{
            (peers::warning_id("other", "mail: down")):stale
        }});
        std::fs::write(events.join("peer-doctor-heard.json"), old.to_string()).unwrap();
        assert_eq!(second.run(None, &red, &red)["new_red"], 1);
        assert!(second.sent.borrow()[1].contains("other mail: down"));
    }

    #[test]
    fn each_fleet_batch_retains_the_peer_turn_that_actually_delivered_it() {
        let runs = runs();
        let mut gap = line("events", false, "dropped events");
        gap.problem = Some(format!("missed relayed events at {}-1", now_ms()));
        let found = vec![(
            Member {
                ssh: Some("box".into()),
                ..member("other")
            },
            vec![
                line("lanes", true, "ok"),
                gap.clone(),
                line("mail", false, "down"),
            ],
        )];
        let did = runs.run(None, &found, &found);
        assert_eq!(did["sent"], true);
        assert_eq!(did["recorded"], true);
        assert_eq!(runs.sent.borrow().len(), 2);
        let kept: Value =
            serde_json::from_slice(&std::fs::read(said(runs.home.path())).unwrap()).unwrap();
        let receipt = &kept[key("other", &gap)];
        assert!(
            receipt["peer_turn"]
                .as_str()
                .unwrap()
                .starts_with("doctor-gap:")
        );
        assert_eq!(receipt["peer_turn"], receipt["inbound_key"]);
        assert!(
            kept["other mail: down"]["peer_turn"]
                .as_str()
                .unwrap()
                .starts_with("doctor:")
        );
        assert_ne!(receipt["peer_turn"], kept["other mail: down"]["peer_turn"]);
        assert_eq!(runs.run(None, &found, &found)["sent"], false);
        let after: Value =
            serde_json::from_slice(&std::fs::read(said(runs.home.path())).unwrap()).unwrap();
        assert_eq!(after[key("other", &gap)]["peer_turn"], receipt["peer_turn"]);
        assert_eq!(after[key("other", &gap)]["at_ms"], receipt["at_ms"]);
        assert_eq!(after["other mail: down"], kept["other mail: down"]);
    }

    #[test]
    fn a_green_fleet_read_separates_two_streaks_even_while_the_old_note_is_fresh() {
        let runs = runs();
        let peer = Member {
            ssh: Some("box".into()),
            ..member("other")
        };
        let red = vec![(
            peer.clone(),
            vec![line("lanes", true, "ok"), line("mail", false, "down")],
        )];
        let mut unrelated = line("messages", true, "could not check");
        unrelated.unread = true;
        let green = vec![(
            peer,
            vec![
                line("lanes", true, "ok"),
                line("mail", true, "up"),
                unrelated,
            ],
        )];
        let events = member("slugger")
            .local_root(Some(runs.home.path()))
            .join("state/events");
        std::fs::create_dir_all(&events).unwrap();
        let now = now_ms();
        let heard = json!({"read_ms":now, "warnings":{
            (peers::warning_id("other", "mail: down")):now - 1
        }});
        std::fs::write(events.join("peer-doctor-heard.json"), heard.to_string()).unwrap();
        let mut unknown = green.clone();
        unknown[0].1[1].unread = true;
        assert_eq!(runs.run(None, &unknown, &unknown)["sent"], false);
        assert_eq!(runs.run(None, &unknown, &unknown)["sent"], false);
        assert_eq!(runs.run(None, &red, &red)["sent"], false);
        assert_eq!(runs.run(None, &red, &red)["sent"], false);
        assert_eq!(runs.run(None, &green, &green)["sent"], false);
        assert_eq!(runs.run(None, &red, &red)["new_red"], 1);
        assert!(runs.sent.borrow()[0].contains("other mail: down"));
    }

    #[test]
    fn the_fleet_reads_a_warning_the_local_scheduler_finished() {
        let runs = runs();
        let root = member("slugger").local_root(Some(runs.home.path()));
        let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        let now = now_ms();
        let id = peers::warning_id("other", "mail: down");
        store
            .put_record("peer_doctor_warnings", &id, &json!(now))
            .unwrap();
        let red = vec![(
            Member {
                ssh: Some("box".into()),
                ..member("other")
            },
            vec![line("lanes", true, "ok"), line("mail", false, "down")],
        )];
        assert_eq!(runs.run(None, &red, &red)["sent"], false);
    }

    #[test]
    fn old_plugin_notices_keep_their_time_and_probe_and_an_unnamed_one_is_dropped() {
        let runs = runs();
        let path = said(runs.home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let at = now_ms();
        let old = "plugin `fake-1`: invalid skill /a\nsecond line";
        let unknown = "plugin `../UNNAMED`: bad";
        let prior = json!({
            format!("slugger bundle: {}",peers::steady(old)): {
                "says":format!("slugger bundle: {old}"), "at_ms":at, "probe":true,
                "peer_turn":"doctor:1"
            },
            format!("slugger bundle: {}",peers::steady(unknown)):format!("slugger bundle: {unknown}"),
            "slugger bundle: no launchd job":{"says":"slugger bundle: no launchd job","at_ms":at,"probe":false}
        });
        std::fs::write(&path, prior.to_string()).unwrap();
        let lines = crate::doctor_report::lines(&json!({
            "lanes":{}, "checks":[{"check":"plugins_and_skills_valid","ok":false}],
            "plugin_diagnostics":["plugin `fake-1`: different wording"],
            "diagnostics":[{"severity":"error","code":"launchd_job_missing","message":"no launchd job"}]
        }));
        let current = vec![(member("slugger"), lines)];
        assert_eq!(runs.run(None, &current, &current)["sent"], false);
        let state = std::fs::read_to_string(&path).unwrap();
        assert!(!state.contains("UNNAMED"));
        let state: Value = serde_json::from_str(&state).unwrap();
        let plugin = &state["slugger bundle: plugins_and_skills_valid:fake-1"];
        assert_eq!(plugin["at_ms"], at);
        assert_eq!(plugin["probe"], true);
        assert_eq!(plugin["peer_turn"], "doctor:1");
        let green = vec![(member("slugger"), vec![line("lanes", true, "ok")])];
        assert_eq!(settled(&runs, &green)["cleared"], 1);
        runs.probe.set(true);
        assert_eq!(settled(&runs, &green)["cleared"], 1);
        let sent = runs.sent.borrow();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].contains("no launchd job") && !sent[0].contains("fake-1"));
        assert!(sent[1].contains("plugin `fake-1` has an invalid skill: /a second line"));
    }

    #[test]
    fn a_check_without_names_adds_nothing_to_a_plugin_another_copy_told_of() {
        let runs = runs();
        let events = member("slugger")
            .local_root(Some(runs.home.path()))
            .join("state/events");
        std::fs::create_dir_all(&events).unwrap();
        let now = now_ms();
        let heard = json!({"read_ms":now, "warnings":{
            (peers::warning_id("other", "bundle: plugins_and_skills_valid:fake-1")):now
        }});
        std::fs::write(events.join("peer-doctor-heard.json"), heard.to_string()).unwrap();
        let read = |why: &[&str]| {
            let mut found = plugins_failed(why);
            found[0].0 = Member {
                ssh: Some("box".into()),
                ..member("other")
            };
            found[0].1.push(line("lanes", true, "ok"));
            found
        };
        let named = read(&["plugin `fake-1`: missing"]);
        let unnamed = read(&[]);
        assert_eq!(runs.run(None, &named, &named)["new_red"], 0);
        assert_eq!(runs.run(None, &unnamed, &unnamed)["new_red"], 0);
        let another = read(&["plugin `fake-2`: missing"]);
        assert_eq!(runs.run(None, &another, &another)["new_red"], 1);
    }

    #[test]
    fn a_different_plugin_on_the_second_look_is_not_a_confirmed_failure() {
        let runs = runs();
        let read = |why| plugins_failed(&[why]);
        let a = read("plugin `fake-1`: missing");
        let b = read("plugin `fake-2`: missing");
        assert_eq!(runs.run(None, &a, &b)["sent"], false);
        assert_eq!(
            runs.run(None, &b, &read("plugin `fake-2`: invalid skill /b"))["new_red"],
            1
        );
        assert!(runs.sent.borrow()[0].contains("plugin `fake-2` has an invalid skill: /b"));
    }

    #[test]
    fn the_wake_keeps_each_plugin_and_its_repair_until_that_plugin_recovers() {
        use std::fs;
        let runs = runs();
        let home = runs.home.path();
        let root = member("slugger").local_root(Some(home));
        fs::create_dir_all(root.join("psyche")).unwrap();
        fs::write(root.join("psyche/SOUL.md"), "test").unwrap();
        let lock: Value =
            serde_json::from_str(include_str!("../../ouro-daemon/desk.lock.json")).unwrap();
        let cache = home
            .join(".cache/ouroboros/desk-v2")
            .join(lock["commit"].as_str().unwrap());
        fs::create_dir_all(&cache).unwrap();
        let read = |names: &[&str]| {
            let lane = json!({"provider":"synthetic","model":"m"});
            let agent = json!({"name":"slugger", "desk":false, "plugins":names,
                "outward":lane, "inner":lane, "senses":{"cli":{"enabled":true}}});
            fs::write(root.join("agent.json"), agent.to_string()).unwrap();
            let mut data = ouro_daemon::Daemon::open(&root)
                .unwrap()
                .with_desk(Some(home.to_path_buf()))
                .doctor();
            data["lanes"] = json!({});
            vec![(member("slugger"), crate::doctor_report::lines(&data))]
        };
        let run = |found: &Read| runs.run(None, found, found);
        let first = read(&["fake-1"]);
        assert_eq!(run(&first)["new_red"], 1);
        let both = read(&["fake-1", "fake-2"]);
        assert_eq!(run(&both)["new_red"], 1);
        let saved = || fs::read_to_string(said(home)).unwrap();
        let before = saved();
        for name in ["fake-1", "fake-2"] {
            assert!(before.contains(&format!("slugger bundle: plugins_and_skills_valid:{name}")));
        }
        fs::write(
            cache.join(".fake-1.missing"),
            "git: `git fetch` failed: no route\nto host",
        )
        .unwrap();
        fs::write(
            cache.join(".fake-2.missing"),
            format!("ourostack/desk has no plugin `fake-2` at Desk {}: correct the name in `plugins` in agent.json, or take it out", lock["version"].as_str().unwrap()),
        )
        .unwrap();
        let changed = read(&["fake-2", "fake-1"]);
        assert_eq!(run(&changed)["sent"], false);
        assert_eq!(before, saved());
        let mut due: Value = serde_json::from_str(&before).unwrap();
        for record in due.as_object_mut().unwrap().values_mut() {
            record["at_ms"] = json!(0);
        }
        fs::write(said(home), due.to_string()).unwrap();
        assert_eq!(run(&changed)["new_red"], 2);
        assert_eq!(settled(&runs, &read(&["fake-2"]))["cleared"], 1);
        assert_eq!(settled(&runs, &read(&[]))["cleared"], 1);
        assert_eq!(saved(), "{}");
        assert_eq!(run(&changed)["new_red"], 2);
        let sent = runs.sent.borrow();
        assert_eq!(sent.len(), 6);
        for (wake, name) in sent[..2].iter().zip(["fake-1", "fake-2"]) {
            assert_eq!(
                wake.lines().nth(1).unwrap(),
                format!(
                    "- slugger bundle: plugin `{name}` is missing and its download hasn't begun. Fix (agent-runnable): the agent's next turn starts it, so run `ouro-v2 doctor` again after that; if it says the same, check that ~/.cache/ouroboros/desk-v2 can be written"
                )
            );
        }
        assert_eq!(
            sent[2].lines().skip(1).take(2).collect::<Vec<_>>(),
            [
                "- slugger bundle: still red, plugin `fake-1` couldn't download: `git fetch` failed: no route to host. Fix (agent-runnable): check Git access to ourostack/desk; the running agent retries automatically",
                "- slugger bundle: still red, ourostack/desk has no plugin `fake-2` at this release. Fix (agent-runnable): correct the name in `plugins` in agent.json or remove it",
            ]
        );
        assert!(sent[3].contains("fake-1") && !sent[3].contains("fake-2"));
        assert!(!sent[4].contains("fake-1") && sent[4].contains("fake-2"));
        assert_eq!(sent[5], sent[2].replace("still red, ", ""));
        assert!(!sent.join("\n").contains("restart"), "{sent:?}");
    }

    /// The report of an agent whose plugin check failed for these reasons.
    fn plugins_failed(why: &[&str]) -> Read {
        let lines = crate::doctor_report::lines(&json!({
            "lanes":{}, "checks":[{"check":"plugins_and_skills_valid","ok":false}],
            "plugin_diagnostics":why
        }));
        vec![(member("slugger"), lines)]
    }

    #[test]
    fn a_download_on_its_way_wakes_nobody_and_hides_neither_its_failure_nor_a_told_one() {
        let runs = runs();
        let coming = plugins_failed(&[
            "plugin `fake-1` isn't on this machine yet: it is downloading. The running agent gets it by itself, and its skills work from the first turn after that",
        ]);
        let failed = plugins_failed(&[
            "ourostack/desk has no plugin `fake-1` at Desk 1: correct the name in `plugins` in agent.json, or take it out",
        ]);
        assert_eq!(runs.run(None, &coming, &coming)["sent"], false);
        assert_eq!(runs.run(None, &failed, &failed)["new_red"], 1);
        assert_eq!(runs.run(None, &coming, &coming)["sent"], false);
        let none = vec![(member("slugger"), vec![line("lanes", true, "ok")])];
        assert_eq!(settled(&runs, &none)["cleared"], 1);
    }

    #[test]
    fn a_conflict_found_first_does_not_clear_one_behind_it() {
        let runs = runs();
        let clash = |a: &str, b: &str| {
            plugins_failed(&[&format!(
                "plugin skills conflict: skill `shared` is provided by both Plugin(\"{a}\") and Plugin(\"{b}\")"
            )])
        };
        let (old, new) = (clash("two", "three"), clash("one", "two"));
        assert_eq!(runs.run(None, &old, &old)["new_red"], 2);
        let did = runs.run(None, &new, &new);
        assert_eq!((&did["new_red"], &did["cleared"]), (&json!(1), &json!(0)));
    }

    #[test]
    fn an_unnamed_plugin_conflict_does_not_clear_either_plugin() {
        let runs = runs();
        let run = |message: &str| {
            let found = plugins_failed(&[message]);
            runs.run(None, &found, &found)
        };
        let both = r#"plugin skills conflict: skill `shared` is provided by both Plugin("one") and Plugin("two")"#;
        assert_eq!(run(both)["new_red"], 2);
        let before = std::fs::read(said(runs.home.path())).unwrap();
        let unclear = run("plugin skills conflict: duplicate skill name `shared`");
        assert_eq!(unclear["cleared"], 0);
        assert_eq!(unclear["sent"], false);
        assert_eq!(std::fs::read(said(runs.home.path())).unwrap(), before);
        assert_eq!(run(both)["sent"], false);
        let one = settled(&runs, &plugins_failed(&["plugin `one`: invalid skill /a"]));
        assert_eq!(one["cleared"], 1);
        assert_eq!(one["new_red"], 0);
        assert!(runs.sent.borrow().last().unwrap().contains("plugin `two`"));
    }

    #[test]
    fn incomplete_plugin_details_neither_clear_nor_repeat_a_known_fault() {
        let runs = runs();
        let mut peer = peers::Doctor::default();
        let mut run = |details: Value, hooks: bool, notices: usize| {
            let data = json!({"lanes": {}, "senses": [], "plugin_diagnostics":details,
                "checks":[{"check":"plugins_and_skills_valid","ok":false},
                          {"check":"hooks_load","ok":hooks}]});
            let m = member("slugger");
            let lines = crate::doctor_fleet::lines_of_outcome(&m, &json!({"data":data}));
            let json: Vec<_> = lines.iter().map(Line::to_json).collect();
            assert_eq!(
                peers::turned_red(&mut peer, &json, &Value::Null, now_ms()).len(),
                notices
            );
            let found = vec![(m, lines)];
            let did = runs.run(None, &found, &found);
            assert_eq!(did["new_red"], notices, "{did}");
            let did = settled(&runs, &found);
            let mut state = serde_json::to_value(&peer).unwrap();
            for at in state["green"].as_object_mut().unwrap().values_mut() {
                *at = json!(at.as_u64().unwrap() - peers::STAYS_GREEN.as_millis() as u64);
            }
            peer = serde_json::from_value(state).unwrap();
            did["cleared"].clone()
        };
        let one = "plugin `fake-1` is not on this machine: check that ourostack/desk has it at Desk 1, then run `ouro-v2 restart`";
        let two = "plugin `fake-2`: invalid skill /b";
        assert_eq!(run(Value::Null, true, 1), 0);
        assert_eq!(run(json!([one]), false, 2), 0);
        assert_eq!(run(Value::Null, true, 0), 1, "only the hooks cleared");
        assert_eq!(run(json!([one]), true, 0), 0);
        assert_eq!(
            run(json!(["plugin `fake-1`: different wording"]), true, 0),
            0
        );
        assert_eq!(run(json!([two, null]), true, 1), 0);
        assert_eq!(run(json!([two, one]), true, 0), 0);
        let invalid = "plugins.lock.json: unpinned plugin `fake-1`: invalid commit";
        assert_eq!(
            run(json!([invalid]), true, 0),
            0,
            "neither tree was checked"
        );
        assert_eq!(run(json!([two, one]), true, 0), 0);
        assert_eq!(run(json!([one]), true, 0), 1);
        assert_eq!(run(json!([two]), true, 1), 1);
        let sent = runs.sent.borrow();
        assert!(sent[0].contains("plugins_and_skills_valid") && sent[0].contains("agent.json"));
        assert!(sent[2].contains("hooks_load") && !sent[2].contains("fake-1"));
        let last = sent.last().unwrap();
        assert!(sent[sent.len() - 2].contains("fake-2"));
        assert!(last.contains("Doctor: no longer listed as red:"));
        assert!(last.contains("slugger bundle:") && last.contains("plugin `fake-1`"));
    }

    #[test]
    fn a_red_line_that_a_second_look_finds_green_is_not_sent() {
        let runs = runs();
        let of = |mail: bool, voice: bool| {
            vec![(
                member("slugger"),
                vec![
                    line("mail", mail, "mail is off"),
                    line("voice", voice, "voice is off"),
                ],
            )]
        };
        assert_eq!(
            runs.run(None, &of(false, true), &of(true, true))["sent"],
            json!(false)
        );
        // Nor is one only the second look finds: the next run looks at it twice.
        assert_eq!(
            runs.run(None, &of(false, true), &of(false, false))["new_red"],
            1
        );
        let sent = runs.sent.borrow();
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].contains("mail is off") && !sent[0].contains("voice"),
            "{}",
            sent[0]
        );
    }

    #[test]
    fn another_copys_login_warning_stays_quiet_when_a_peer_reminder_is_due() {
        let runs = runs();
        let root = member("slugger").local_root(Some(runs.home.path()));
        let events = root.join("state/events");
        std::fs::create_dir_all(&events).unwrap();
        let now = now_ms();
        let due = now - peers::SAY_AGAIN.as_millis() as u64;
        let login = format!("{LOGIN_AT_BOOT} 1");
        let heard = json!({"read_ms":now, "warnings":{
            (peers::warning_id("other", &format!("custody: {login}"))):due,
            (peers::warning_id("other", "mail: down")):due
        }});
        std::fs::write(events.join("peer-doctor-heard.json"), heard.to_string()).unwrap();
        let peer = Member {
            ssh: Some("box".into()),
            ..member("other")
        };
        let mut unknown = line("custody", true, "unknown at the last restart");
        unknown.problem = Some(LOGIN_AT_BOOT.into());
        unknown.unread = true;
        let first = vec![(peer.clone(), vec![line("lanes", true, "ok"), unknown])];
        assert_eq!(runs.run(None, &first, &first)["sent"], false);
        let mut replacement = line("custody", false, "replaced at this boot");
        replacement.problem = Some(login);
        let red = vec![(
            peer,
            vec![
                line("lanes", true, "ok"),
                replacement,
                line("mail", false, "down"),
            ],
        )];
        assert_eq!(runs.run(None, &red, &red)["new_red"], 1);
        let sent = runs.sent.borrow();
        assert!(sent[0].contains("other mail: down"));
        assert!(!sent[0].contains("replaced at this boot"));
        drop(sent);
        let mut later = red;
        later[0].1[1].problem = Some(format!("{LOGIN_AT_BOOT} 2"));
        assert_eq!(runs.run(None, &later, &later)["new_red"], 1);
        assert!(runs.sent.borrow()[1].contains("replaced at this boot"));
    }

    #[test]
    fn login_replacement_is_news_once_not_a_recurring_repair() {
        let mut replacement = line("custody", false, "replaced at this boot");
        replacement.problem = Some(format!("{LOGIN_AT_BOOT} 1"));
        let red = vec![(member("one"), vec![replacement])];
        let first = to_say(&red, &BTreeMap::new(), 0);
        assert_eq!(first.len(), 1);
        let told = BTreeMap::from([(first[0].0.clone(), 0)]);
        assert!(to_say(&red, &told, peers::SAY_AGAIN.as_millis() as u64).is_empty());
    }

    #[test]
    fn a_line_still_red_hours_later_is_said_again_unless_it_needs_a_person() {
        let runs = runs();
        let mut choice = line("copies", false, "one copy");
        choice.actor = Some("human-choice".into());
        let mut required = line("custody", false, "login unverified");
        required.actor = Some("human-required".into());
        let red = vec![(
            member("slugger"),
            vec![
                line("lanes", true, "ok"),
                line("mail", false, "mail is off"),
                choice,
                required,
            ],
        )];
        assert_eq!(runs.run(None, &red, &red)["new_red"], 3);
        assert!(runs.sent.borrow()[0].contains("login unverified"));
        assert_eq!(runs.run(None, &red, &red)["new_red"], 0);
        // Only the time it was told is older now.
        let path = said(runs.home.path());
        let mut kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let hours = peers::SAY_AGAIN.as_millis() as u64;
        for told in kept.as_object_mut().unwrap().values_mut() {
            told["at_ms"] = json!(told["at_ms"].as_u64().unwrap() - hours);
        }
        std::fs::write(&path, kept.to_string()).unwrap();
        assert_eq!(runs.run(None, &red, &red)["new_red"], 1);
        assert_eq!(runs.run(None, &red, &red)["new_red"], 0);
        {
            let sent = runs.sent.borrow();
            assert!(!sent[1].contains("login unverified"), "{}", sent[1]);
            assert!(
                sent[1].contains("- slugger mail: still red, mail is off"),
                "{}",
                sent[1]
            );
        }
        let green = vec![(member("slugger"), vec![line("lanes", true, "ok")])];
        assert_eq!(settled(&runs, &green)["cleared"], 3);
        assert_eq!(runs.run(None, &red, &red)["new_red"], 3);
        // What an older version kept has no time: it was told by the file's last write,
        // and that file was elsewhere.
        let old = json!({"slugger mail: mail is off": "slugger mail: mail is off",
                         "slugger copies: one copy": "slugger copies: one copy",
                         "slugger custody: login unverified": "slugger custody: login unverified"});
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir_all(runs.home.path().join(".ouro-cli")).unwrap();
        std::fs::write(told_before(runs.home.path()), old.to_string()).unwrap();
        assert_eq!(runs.run(None, &red, &red)["new_red"], 0);
        // Nor whether only a run that probes could see it, so only one of those clears it.
        assert_eq!(runs.run(None, &green, &green)["cleared"], 0);
        runs.probe.set(true);
        assert_eq!(settled(&runs, &green)["cleared"], 3);
    }

    #[test]
    fn stored_gaps_are_visible_but_told_once_across_own_fleet_and_peer_reads() {
        use ouro_core::{Clock, ManualClock};
        use ouro_daemon::senses::{events, peers::Doctor};
        use std::cell::RefCell;
        use std::sync::Arc;

        for second_hour in [6, 25] {
            let runs = runs();
            let root = member("slugger").local_root(Some(runs.home.path()));
            std::fs::create_dir_all(root.join("psyche")).unwrap();
            std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
            std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
            let token = root.join("state/events-token");
            std::fs::create_dir_all(root.join("state")).unwrap();
            std::fs::write(&token, "synthetic").unwrap();
            std::fs::write(
                root.join("agent.json"),
                json!({
                    "name":"slugger",
                    "outward":{"provider":"synthetic","model":"synthetic"},
                    "inner":{"provider":"synthetic","model":"synthetic"},
                    "senses":{"cli":{"enabled":true},"events":{"enabled":true,
                        "relay":"http://127.0.0.1:1","tokenFile":token}}
                })
                .to_string(),
            )
            .unwrap();
            let clock = Arc::new(ManualClock::new(now_ms()));
            let daemon = ouro_daemon::Daemon::open(&root)
                .unwrap()
                .with_clock(clock.clone());
            let gap = |at| {
                let store = daemon.arc_store().unwrap();
                let body = json!({"at_ms":clock.now_ms(),
                    "gap":{"missed":3,"at_ms":at,"since_ms":at}});
                match store.get_record("event_relay", "cursor").unwrap() {
                    Some(record) => {
                        store.cas_update("event_relay", "cursor", record.generation, &body)
                    }
                    None => store.put_record("event_relay", "cursor", &body),
                }
                .unwrap();
            };
            let read = || {
                let data = json!({"events":events::doctor(&daemon), "lanes":{}});
                let mut lines = crate::doctor_report::lines(&data);
                lines.retain(|line| matches!(line.area.as_str(), "events" | "lanes"));
                lines.push(line("mail", false, "mail is off"));
                vec![(member("slugger"), lines)]
            };
            gap(clock.now_ms());
            let first = read();
            let event = first[0]
                .1
                .iter()
                .find(|line| line.area == "events")
                .unwrap();
            assert!(!event.ok);
            assert_eq!(
                event.to_json()["problem"],
                events::doctor(&daemon).unwrap()["problem"]
            );
            assert!(
                crate::doctor_report::render("slugger", &first[0].1)
                    .join("\n")
                    .contains("dropped 3 events")
            );
            let failed = tell(
                "slugger",
                &[member("slugger")],
                &mut first.clone(),
                runs.home.path(),
                Run::default(),
                &|_| first.clone(),
                &|_, _| Err("offline".into()),
            );
            assert_eq!(failed["error"], "offline");
            let pending: Value =
                serde_json::from_slice(&std::fs::read(said(runs.home.path())).unwrap()).unwrap();
            assert_eq!(pending.as_object().unwrap().len(), 1);
            assert_eq!(
                pending.as_object().unwrap().values().next().unwrap()["pending"],
                true
            );
            assert_eq!(runs.run(None, &first, &first)["new_red"], 2);
            let peer_sent = RefCell::new(Vec::new());
            let send = |fresh: &[String], _: Option<&str>| {
                peer_sent.borrow_mut().extend_from_slice(fresh);
                Ok(())
            };
            let as_json = |read: &Read| {
                read[0]
                    .1
                    .iter()
                    .filter(|line| line.area == "events")
                    .map(Line::to_json)
                    .collect::<Vec<_>>()
            };
            // A peer watch starting after the fleet doctor adopts its receipt.
            peers::tell_red(
                &root,
                "slugger",
                &mut Doctor::default(),
                &as_json(&first),
                clock.now_ms(),
                &send,
            )
            .unwrap();
            assert!(peer_sent.borrow().is_empty());
            for hour in 1..=25 {
                clock.advance(60 * 60_000);
                age(&runs, 60 * 60_000);
                if hour == second_hour {
                    gap(clock.now_ms());
                    let next = read();
                    // Conversely, a peer notice is not repeated by the fleet doctor.
                    peers::tell_red(
                        &root,
                        "slugger",
                        &mut Doctor::default(),
                        &as_json(&next),
                        clock.now_ms(),
                        &send,
                    )
                    .unwrap();
                }
                let found = read();
                let did = runs.run(None, &found, &found);
                assert_eq!(
                    did["cleared"], 0,
                    "a historical gap does not recover: {did}"
                );
                let visible = found[0]
                    .1
                    .iter()
                    .find(|line| line.area == "events")
                    .unwrap();
                if hour < 24 || hour >= second_hour {
                    assert!(!visible.ok, "the current gap remains visible");
                }
            }
            let own = runs.sent.borrow();
            assert_eq!(
                own.iter()
                    .filter(|text| text.contains("dropped 3 events"))
                    .count(),
                1
            );
            assert_eq!(
                peer_sent.borrow().len(),
                1,
                "one fresh notice for the next gap"
            );
            assert_eq!(
                own.iter()
                    .filter(|text| text.contains("- slugger mail:"))
                    .count(),
                5
            );
            let kept: BTreeMap<String, Value> =
                serde_json::from_slice(&std::fs::read(said(runs.home.path())).unwrap()).unwrap();
            assert_eq!(
                kept.keys()
                    .filter(|key| peers::gap_source(key).is_some())
                    .count(),
                2
            );
        }
    }

    #[test]
    fn failed_gaps_keep_their_payloads_without_acknowledging_new_alerts_or_other_gaps() {
        use std::cell::RefCell;

        let runs = runs();
        let root = member("slugger").local_root(Some(runs.home.path()));
        std::fs::create_dir_all(&root).unwrap();
        let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        let gap = |id, says| {
            let mut gap = line("events", false, says);
            gap.problem = Some(format!("missed relayed events at {id}"));
            gap
        };
        let first = vec![(
            member("slugger"),
            vec![line("lanes", true, "ok"), gap(7, "dropped 3 events")],
        )];
        let run = |found: &Read, send: &dyn Fn(&str, &str) -> Result<(), String>| {
            tell(
                "slugger",
                &[member("slugger")],
                &mut found.clone(),
                runs.home.path(),
                Run {
                    read_ms: now_ms(),
                    ..Run::default()
                },
                &|_| found.clone(),
                send,
            )
        };
        let journal = |text: &str, key: &str| {
            store
                .record_inbound(
                    &ouro_arc::InboundEvent {
                        transport: "mcp",
                        idempotency_key: key,
                        payload: &json!({"session":"mcp:local:doctor","message":text}),
                    },
                    7,
                )
                .unwrap();
        };
        let old_key = RefCell::new(String::new());
        assert_eq!(
            run(&first, &|text, key| {
                *old_key.borrow_mut() = key.to_string();
                journal(text, key);
                for _ in 0..3 {
                    store.begin_turn(key, 3, 7).unwrap();
                    store
                        .fail_turn(key, "synthetic no-step failure", 3)
                        .unwrap();
                }
                Err("synthetic delivery failed".into())
            })["sent"],
            false
        );
        assert!(!arrived(&root, &old_key.borrow()));
        assert!(notice_result("slugger", &json!({"status":"abandoned"})).is_err());
        let h_key = RefCell::new(String::new());
        let accepted = RefCell::new(Vec::new());
        let mut next = first.clone();
        next[0].1[1].says = "dropped 5 events".into();
        next[0].1.push(line("mail", false, "mail is off"));
        next[0].1.push(gap(9, "dropped 9 events"));
        let partial = run(&next, &|text, key| {
            journal(text, key);
            store.begin_turn(key, 3, 8).unwrap();
            if text.contains("dropped 9 events") {
                *h_key.borrow_mut() = key.to_string();
                store.fail_turn(key, "synthetic offline", 3).unwrap();
                return Err("second gap is offline".into());
            }
            if text.contains("mail is off") {
                assert!(!text.contains("dropped"));
            } else {
                assert!(text.contains("dropped 3 events"));
                assert!(!text.contains("dropped 5 events"));
                assert_ne!(key, old_key.borrow().as_str());
            }
            store.complete_turn(key).unwrap();
            accepted.borrow_mut().push(text.to_string());
            Ok(())
        });
        assert_eq!(partial["sent"], true);
        assert_eq!(partial["recorded"], false);
        assert!(
            partial["error"]
                .as_str()
                .unwrap()
                .contains("2 notice deliveries accepted")
        );
        let mut last = next.clone();
        last[0].1[3].says = "dropped 12 events".into();
        assert_eq!(
            run(&last, &|text, key| {
                assert_eq!(key, h_key.borrow().as_str());
                assert!(text.contains("dropped 9 events"));
                assert!(!text.contains("dropped 12 events") && !text.contains("mail is off"));
                journal(text, key);
                store.begin_turn(key, 3, 9).unwrap();
                store.complete_turn(key).unwrap();
                accepted.borrow_mut().push(text.to_string());
                Ok(())
            })["sent"],
            true
        );
        assert_eq!(accepted.borrow().len(), 3);
        let replay = ouro_arc::query_readonly_sql(
            &ouro_arc::bundle_db_path(&root),
            "SELECT json_extract(j.payload, '$.message') AS message FROM inbound_journal j JOIN turn_attempts t \
             ON t.inbound_key = j.idempotency_key WHERE t.status <> 'abandoned'",
            Default::default(),
        )
        .unwrap();
        assert_eq!(replay.rows.len(), 3);
        assert_eq!(
            replay
                .rows
                .iter()
                .filter(|row| row["message"]
                    .as_str()
                    .is_some_and(|text| text.contains("mail is off") && !text.contains("dropped")))
                .count(),
            1
        );
        assert_eq!(
            run(&last, &|_, _| Err("nothing should be resent".into()))["new_red"],
            0
        );
        let mut identical_text = last.clone();
        identical_text[0].1[3] = gap(11, "dropped 9 events");
        assert_eq!(
            run(&identical_text, &|text, key| {
                assert_ne!(key, h_key.borrow().as_str());
                assert!(text.contains("dropped 9 events"));
                journal(text, key);
                store.begin_turn(key, 3, 10).unwrap();
                store.complete_turn(key).unwrap();
                Ok(())
            })["sent"],
            true
        );
    }

    #[test]
    #[allow(clippy::panic)]
    fn accepted_gap_turns_remain_accountable_until_a_step_or_completion() {
        use std::cell::RefCell;
        use std::panic::{AssertUnwindSafe, catch_unwind};

        for outcome in ["completed", "stepped", "abandoned", "spared", "refused"] {
            let runs = runs();
            let root = member("slugger").local_root(Some(runs.home.path()));
            std::fs::create_dir_all(&root).unwrap();
            let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
            let mut gap = line("events", false, "dropped 3 events");
            gap.problem = Some("missed relayed events at 7".into());
            let found = vec![(member("slugger"), vec![line("lanes", true, "ok"), gap])];
            let run = |found: &Read, send: &dyn Fn(&str, &str) -> Result<(), String>| {
                tell(
                    "slugger",
                    &[member("slugger")],
                    &mut found.clone(),
                    runs.home.path(),
                    Run {
                        read_ms: now_ms(),
                        ..Run::default()
                    },
                    &|_| found.clone(),
                    send,
                )
            };
            let saved = RefCell::new((String::new(), String::new()));
            assert_eq!(
                run(&found, &|text, key| {
                    *saved.borrow_mut() = (text.to_string(), key.to_string());
                    store
                        .record_inbound(
                            &ouro_arc::InboundEvent {
                                transport: "mcp",
                                idempotency_key: key,
                                payload: &json!({"session":"mcp:local:doctor","message":text}),
                            },
                            7,
                        )
                        .unwrap();
                    store.begin_turn(key, 3, 7).unwrap();
                    Ok(())
                })["sent"],
                true
            );
            peers::tell_red(
                &root,
                "slugger",
                &mut peers::Doctor::default(),
                &[found[0].1[1].to_json()],
                8,
                &|_, _| Err("a pending own delivery must not cause a peer wake".into()),
            )
            .unwrap();
            assert_eq!(
                run(&found, &|_, _| Err("already pending".into()))["new_red"],
                0
            );
            let (original, key) = saved.into_inner();
            match outcome {
                "completed" => store.complete_turn(&key).unwrap(),
                "refused" => {
                    store
                        .note_turn_error(&key, "synthetic permanent refusal")
                        .unwrap();
                    store.complete_turn(&key).unwrap();
                }
                _ => {
                    if outcome == "stepped" {
                        store.note_turn_step(&key, "v2-0.0.1").unwrap();
                        store.fail_turn(&key, "synthetic later failure", 3).unwrap();
                    }
                    if outcome == "spared" {
                        store.note_update_cuts_turns().unwrap();
                        store.fail_turn(&key, "synthetic restart", 3).unwrap();
                    }
                    for _ in 0..3 {
                        store.begin_turn(&key, 3, 8).unwrap();
                        store
                            .fail_turn(&key, "synthetic no-step failure", 3)
                            .unwrap();
                    }
                }
            }
            drop(store);
            let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
            let mut changed = found.clone();
            changed[0].1[1].says = "dropped 5 events".into();
            if outcome == "abandoned" {
                changed[0].1.push(line("mail", false, "mail is off"));
                let interrupted =
                    catch_unwind(AssertUnwindSafe(|| {
                        run(&changed, &|text, next_key| {
                            assert!(text.contains("mail is off") && !text.contains("dropped"));
                            store.record_inbound(&ouro_arc::InboundEvent {
                            transport: "mcp", idempotency_key: next_key,
                            payload: &json!({"session":"mcp:local:doctor","message":text}),
                        }, 9).unwrap();
                            store.begin_turn(next_key, 3, 9).unwrap();
                            store.complete_turn(next_key).unwrap();
                            panic!("synthetic stop after another notice, before the gap retry");
                        })
                    }));
                assert!(interrupted.is_err());
                let receipts: Value =
                    serde_json::from_slice(&std::fs::read(said(runs.home.path())).unwrap())
                        .unwrap();
                assert_eq!(
                    receipts["slugger events: missed relayed events at 7"]["message"],
                    original
                );
            }
            let retry = matches!(outcome, "abandoned" | "spared" | "refused");
            let delivered = std::cell::Cell::new(0);
            assert_eq!(
                run(&changed, &|text, next_key| {
                    assert!(retry);
                    assert_eq!(text, original);
                    assert_ne!(next_key, key);
                    store
                        .record_inbound(
                            &ouro_arc::InboundEvent {
                                transport: "mcp",
                                idempotency_key: next_key,
                                payload: &json!({"session":"mcp:local:doctor","message":text}),
                            },
                            9,
                        )
                        .unwrap();
                    store.begin_turn(next_key, 3, 9).unwrap();
                    store.complete_turn(next_key).unwrap();
                    delivered.set(delivered.get() + 1);
                    Ok(())
                })["sent"],
                retry
            );
            assert_eq!(delivered.get(), usize::from(retry));
            assert_eq!(
                run(&changed, &|_, _| Err("already completed".into()))["new_red"],
                0
            );
        }
    }

    #[test]
    fn a_busy_writer_defers_once_only_login_notices_until_the_next_run() {
        let runs = runs();
        let root = member("slugger").local_root(Some(runs.home.path()));
        let mut gap = line("events", false, "dropped 3 events");
        gap.problem = Some("missed relayed events at 7".into());
        let mut login = line("custody", false, "replaced at this boot");
        login.problem = Some(format!("{LOGIN_AT_BOOT} 1"));
        let found = vec![(
            member("slugger"),
            vec![line("lanes", true, "ok"), gap, login],
        )];
        let lock = peers::lock_doctor_said(&root).unwrap();
        assert_eq!(runs.run(None, &found, &found)["sent"], false);
        assert!(runs.sent.borrow().is_empty());
        drop(lock);
        assert_eq!(runs.run(None, &found, &found)["new_red"], 2);
        assert_eq!(runs.sent.borrow().len(), 2);
        assert_eq!(runs.run(None, &found, &found)["new_red"], 0);
        assert_eq!(
            runs.sent
                .borrow()
                .iter()
                .filter(|text| text.contains("replaced at this boot"))
                .count(),
            1
        );
    }

    #[test]
    fn slow_answers_have_not_cleared_while_their_sense_is_red_for_something_else() {
        let now = |imessage| {
            let lines = vec![line("lanes", true, "ok"), line("imessage", imessage, "x")];
            [(member("slugger"), lines)]
        };
        let told = "slugger imessage answers: sense_answers_slow";
        assert!(unread(told, &now(false)));
        assert!(!unread(told, &now(true)));
    }

    #[test]
    fn unreadable_receipts_still_leave_ending_sign_ins_with_their_own_agent_and_copy() {
        for elsewhere in [false, true] {
            let runs = runs();
            let mut found = ending(now_ms() + 20 * 60 * 60_000);
            if elsewhere {
                found[0].0 = member("kit");
            } else {
                *runs.copies.borrow_mut() = json!([
                    {"machine":"nora-one","here":true,"alive":true},
                    {"machine":"nora-two","here":false,"alive":true,
                        "ends_told":[{"key":ENDS,"ends_ms":found[0].1[1].ends_ms}]}
                ]);
            }
            found[0].1.push(line("mail", false, "mail is off"));
            let path = said(runs.home.path());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "broken JSON").unwrap();
            let did = runs.run(None, &found, &found);
            assert_eq!(did["sent"], true);
            assert_eq!(did["recorded"], false);
            assert!(
                did["error"]
                    .as_str()
                    .unwrap()
                    .contains("cannot read doctor notice state")
            );
            assert_eq!(runs.sent.borrow().len(), 1);
            assert!(runs.sent.borrow()[0].contains("mail is off"));
            assert!(!runs.sent.borrow()[0].contains("the sign-in ends"));
        }
    }

    #[test]
    fn peer_first_receipts_do_not_replace_home_legacy_adoption_or_due_reminders() {
        let runs = runs();
        let root = member("slugger").local_root(Some(runs.home.path()));
        let legacy = told_before(runs.home.path());
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, json!({
            "slugger events: missed relayed events":{"says":"slugger events: dropped 3 events","at_ms":8,"probe":false},
            "slugger mail: mail is off":{"says":"slugger mail: mail is off","at_ms":now_ms(),"probe":false}
        }).to_string()).unwrap();
        let peer_gap = json!({"area":"events","ok":false,
            "problem":"missed relayed events at 9","says":"dropped other events"});
        peers::tell_red(
            &root,
            "other",
            &mut peers::Doctor::default(),
            &[peer_gap],
            9,
            &|_, _| Ok(()),
        )
        .unwrap();
        let mut gap = line("events", false, "dropped 3 events");
        gap.problem = Some("missed relayed events at 7".into());
        let mut found = vec![(
            member("slugger"),
            vec![
                line("lanes", true, "ok"),
                gap,
                line("mail", false, "mail is off"),
            ],
        )];
        assert_eq!(runs.run(None, &found, &found)["sent"], false);
        assert!(runs.sent.borrow().is_empty());
        found[0].1[1].problem = Some("missed relayed events at 10".into());
        assert_eq!(runs.run(None, &found, &found)["new_red"], 1);
        let path = said(runs.home.path());
        let mut kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        kept["slugger mail: mail is off"]["at_ms"] =
            json!(now_ms() - peers::SAY_AGAIN.as_millis() as u64);
        std::fs::write(&path, kept.to_string()).unwrap();
        assert_eq!(runs.run(None, &found, &found)["new_red"], 1);
        assert_eq!(runs.sent.borrow().len(), 2);
        assert!(!runs.sent.borrow()[1].contains("dropped"));
    }

    #[test]
    fn an_incomplete_epoch_dated_run_does_not_readopt_a_cleared_home_receipt() {
        let runs = runs();
        let root = member("slugger").local_root(Some(runs.home.path()));
        let legacy = told_before(runs.home.path());
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(
            &legacy,
            json!({"slugger mail: mail is off":{
                "says":"slugger mail: mail is off","at_ms":1,"probe":false,"green_ms":2
            }})
            .to_string(),
        )
        .unwrap();
        peers::tell_red(&root, "other", &mut peers::Doctor::default(),
            &[json!({"area":"events","ok":false,"problem":"missed relayed events at 9","says":"other loss"})],
            9, &|_, _| Ok(())).unwrap();
        let mut gap = line("events", false, "dropped 3 events");
        gap.problem = Some("missed relayed events at 7".into());
        let found = vec![(
            member("slugger"),
            vec![
                line("lanes", true, "ok"),
                line("mail", true, "mail works"),
                gap,
            ],
        )];
        let cleared = std::cell::Cell::new(0);
        let did = tell(
            "slugger",
            &[member("slugger")],
            &mut found.clone(),
            runs.home.path(),
            Run {
                read_ms: now_ms(),
                ..Run::default()
            },
            &|_| found.clone(),
            &|text, _| {
                if text.contains("no longer listed as red") {
                    cleared.set(cleared.get() + 1);
                    Ok(())
                } else {
                    Err("synthetic gap failure".into())
                }
            },
        );
        assert_eq!(did["sent"], true);
        assert_eq!(did["recorded"], false);
        assert_eq!(cleared.get(), 1);
        assert_eq!(
            std::fs::metadata(said(runs.home.path()))
                .unwrap()
                .modified()
                .unwrap(),
            std::time::UNIX_EPOCH
        );
        assert_eq!(runs.run(None, &found, &found)["sent"], true);
        assert_eq!(runs.sent.borrow().len(), 1);
        assert!(!runs.sent.borrow()[0].contains("no longer listed as red"));
    }

    #[test]
    fn a_retry_still_on_the_peer_report_respects_another_copys_completed_notice() {
        let runs = runs();
        let mut gap = line("events", false, "dropped events");
        gap.problem = Some("missed relayed events at 7-1".into());
        let found = vec![(
            Member {
                ssh: Some("box".into()),
                ..member("other")
            },
            vec![line("lanes", true, "ok"), gap],
        )];
        let failed = tell(
            "slugger",
            &[member("slugger")],
            &mut found.clone(),
            runs.home.path(),
            Run::default(),
            &|_| found.clone(),
            &|_, _| Err("delivery failed".into()),
        );
        assert_eq!(failed["sent"], false);
        let root = member("slugger").local_root(Some(runs.home.path()));
        let events = root.join("state/events");
        std::fs::create_dir_all(&events).unwrap();
        let now = now_ms();
        let heard = json!({"read_ms":now, "warnings":{
            (peers::warning_id("other", "events: missed relayed events at 7-1")):now
        }});
        std::fs::write(events.join("peer-doctor-heard.json"), heard.to_string()).unwrap();
        assert_eq!(runs.run(None, &found, &found)["sent"], false);
        assert!(runs.sent.borrow().is_empty());
    }

    #[test]
    fn an_undelivered_gap_retries_after_its_display_expires_even_beside_a_new_gap() {
        for abandoned in [false, true] {
            for new_gap in [false, true] {
                let runs = runs();
                let root = member("slugger").local_root(Some(runs.home.path()));
                let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
                let mut gap = line("events", false, "original dropped events");
                gap.problem = Some("missed relayed events at 7-1".into());
                let key = key("slugger", &gap);
                let found = vec![(member("slugger"), vec![line("lanes", true, "ok"), gap])];
                let failed = tell(
                    "slugger",
                    &[member("slugger")],
                    &mut found.clone(),
                    runs.home.path(),
                    Run::default(),
                    &|_| found.clone(),
                    &|text, key| {
                        if abandoned {
                            store
                                .record_inbound(
                                    &ouro_arc::InboundEvent {
                                        transport: "mcp",
                                        idempotency_key: key,
                                        payload: &json!({"session":"mcp:local:doctor","message":text}),
                                    },
                                    7,
                                )
                                .unwrap();
                            for _ in 0..3 {
                                store.begin_turn(key, 3, 7).unwrap();
                                store.fail_turn(key, "synthetic failure", 3).unwrap();
                            }
                        }
                        Err("delivery failed".into())
                    },
                );
                assert_eq!(failed["sent"], false);
                let saved: Value =
                    serde_json::from_slice(&std::fs::read(said(runs.home.path())).unwrap())
                        .unwrap();
                let original = saved[&key]["message"].as_str().unwrap();
                age(&runs, 25 * 60 * 60_000);
                let mut expired = vec![(
                    member("slugger"),
                    vec![line("lanes", true, "ok"), line("events", true, "caught up")],
                )];
                if new_gap {
                    let mut gap = line("events", false, "a different later loss");
                    gap.problem = Some("missed relayed events at 9-2".into());
                    expired[0].1[1] = gap;
                }
                assert_eq!(runs.run(None, &expired, &expired)["sent"], true);
                let sent = runs.sent.borrow();
                assert_eq!(sent.len(), 1 + usize::from(new_gap));
                assert_eq!(
                    sent.iter().filter(|text| text.as_str() == original).count(),
                    1
                );
                drop(sent);
                assert_eq!(runs.run(None, &expired, &expired)["sent"], false);
            }
        }
    }

    #[test]
    fn a_legacy_gap_receipt_is_adopted_without_a_new_notice() {
        let runs = runs();
        let path = said(runs.home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            json!({
                "slugger events: missed relayed events":{
                    "says":"slugger events: dropped 3 events","at_ms":8,"probe":false}
            })
            .to_string(),
        )
        .unwrap();
        let mut gap = line("events", false, "dropped 3 events");
        gap.problem = Some("missed relayed events at 7".into());
        let found = vec![(member("slugger"), vec![line("lanes", true, "ok"), gap])];
        assert_eq!(runs.run(None, &found, &found)["sent"], false);
        assert!(runs.sent.borrow().is_empty());
        let mut next = found.clone();
        next[0].1[1].problem = Some("missed relayed events at 9".into());
        assert_eq!(runs.run(None, &next, &next)["new_red"], 1);
    }

    #[test]
    #[allow(clippy::panic)]
    fn a_cli_gap_delivery_interrupted_before_or_after_acceptance_is_retried_once() {
        use std::cell::Cell;
        use std::panic::{AssertUnwindSafe, catch_unwind};

        for accepted in [false, true] {
            let runs = runs();
            let root = member("slugger").local_root(Some(runs.home.path()));
            std::fs::create_dir_all(&root).unwrap();
            let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
            let mut gap = line("events", false, "dropped 3 events");
            gap.problem = Some("missed relayed events at 7".into());
            let found = vec![(member("slugger"), vec![line("lanes", true, "ok"), gap])];
            let accept = |key: &str| {
                store
                    .record_inbound(
                        &ouro_arc::InboundEvent {
                            transport: "mcp",
                            idempotency_key: key,
                            payload: &json!({"session":"mcp:local:doctor"}),
                        },
                        7,
                    )
                    .unwrap();
                store.begin_turn(key, 3, 7).unwrap();
            };
            let crashed = catch_unwind(AssertUnwindSafe(|| {
                tell(
                    "slugger",
                    &[member("slugger")],
                    &mut found.clone(),
                    runs.home.path(),
                    Run::default(),
                    &|_| found.clone(),
                    &|_, key| {
                        if accepted {
                            accept(key);
                        }
                        panic!("synthetic restart before receipt confirmation");
                    },
                );
            }));
            assert!(crashed.is_err());
            let deliveries = Cell::new(usize::from(accepted));
            let did = tell(
                "slugger",
                &[member("slugger")],
                &mut found.clone(),
                runs.home.path(),
                Run::default(),
                &|_| found.clone(),
                &|text, key| {
                    assert!(text.contains("dropped 3 events"));
                    accept(key);
                    deliveries.set(deliveries.get() + 1);
                    Ok(())
                },
            );
            assert_eq!(did["sent"], !accepted);
            assert_eq!(deliveries.get(), 1);
            assert_eq!(runs.run(None, &found, &found)["sent"], false);
        }
    }

    #[test]
    fn unreadable_receipts_and_unavailable_locks_do_not_acknowledge_unsent_content() {
        use std::cell::RefCell;

        for corrupt in [false, true] {
            let runs = runs();
            let root = member("slugger").local_root(Some(runs.home.path()));
            std::fs::create_dir_all(&root).unwrap();
            let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
            let mut gap = line("events", false, "dropped 3 events");
            gap.problem = Some("missed relayed events at 7".into());
            let first = vec![(
                member("slugger"),
                vec![
                    line("lanes", true, "ok"),
                    gap,
                    line("mail", false, "mail is off"),
                ],
            )];
            let keys = RefCell::new(Vec::new());
            let accept = |_: &str, key: &str| {
                assert!(
                    !keys.borrow().iter().any(|old| old == key),
                    "new content needs a new delivery"
                );
                keys.borrow_mut().push(key.to_string());
                store
                    .record_inbound(
                        &ouro_arc::InboundEvent {
                            transport: "mcp",
                            idempotency_key: key,
                            payload: &json!({"session":"mcp:local:doctor"}),
                        },
                        7,
                    )
                    .unwrap();
                store.begin_turn(key, 3, 7).unwrap();
                Ok(())
            };
            assert_eq!(
                tell(
                    "slugger",
                    &[member("slugger")],
                    &mut first.clone(),
                    runs.home.path(),
                    Run::default(),
                    &|_| first.clone(),
                    &accept
                )["sent"],
                true
            );
            age(&runs, peers::SAY_AGAIN.as_millis() as u64);
            let path = said(runs.home.path());
            if corrupt {
                std::fs::write(&path, "broken JSON").unwrap();
            } else {
                let lock = path.with_extension("lock");
                std::fs::remove_file(&lock).unwrap();
                std::fs::create_dir(&lock).unwrap();
            }
            let mut next = first.clone();
            let mut custody = line("custody", false, "login needs a person");
            custody.actor = Some("human-required".into());
            next[0].1.push(custody);
            let did = tell(
                "slugger",
                &[member("slugger")],
                &mut next.clone(),
                runs.home.path(),
                Run::default(),
                &|_| next.clone(),
                &|text, key| {
                    assert!(!text.contains("dropped 3 events"));
                    assert!(text.contains("mail is off") && text.contains("login needs a person"));
                    accept(text, key)
                },
            );
            assert_eq!(did["sent"], true);
            assert_eq!(did["recorded"], false);
            assert!(
                did["error"]
                    .as_str()
                    .unwrap()
                    .contains("gap notices withheld")
            );
            assert_eq!(keys.borrow().len(), 3);
        }
    }

    #[test]
    fn two_copies_gaps_keep_their_receipts_and_a_peer_write_cannot_be_overwritten() {
        let runs = runs();
        let gap = |at| {
            let mut gap = line("events", false, "dropped 3 events");
            gap.problem = Some(format!("missed relayed events at {at}"));
            gap
        };
        let away = Member {
            ssh: Some("synthetic".into()),
            ..member("slugger")
        };
        let both = vec![
            (member("slugger"), vec![line("lanes", true, "ok"), gap(1)]),
            (away, vec![line("lanes", true, "ok"), gap(2)]),
        ];
        assert_eq!(runs.run(None, &both, &both)["new_red"], 2);
        for _ in 0..4 {
            age(&runs, peers::SAY_AGAIN.as_millis() as u64);
            assert_eq!(runs.run(None, &both, &both)["sent"], false);
        }
        let only_new = vec![(member("slugger"), vec![line("lanes", true, "ok"), gap(3)])];
        let root = member("slugger").local_root(Some(runs.home.path()));
        let did = tell(
            "slugger",
            &[member("slugger")],
            &mut only_new.clone(),
            runs.home.path(),
            Run::default(),
            &|_| {
                peers::tell_red(
                    &root,
                    "slugger",
                    &mut peers::Doctor::default(),
                    &[gap(4).to_json()],
                    now_ms(),
                    &|_, _| Ok(()),
                )
                .unwrap();
                only_new.clone()
            },
            &|_, _| Ok(()),
        );
        assert_eq!(did["told_meanwhile"], true);
        let kept: BTreeMap<String, Value> =
            serde_json::from_slice(&std::fs::read(said(runs.home.path())).unwrap()).unwrap();
        assert!(kept.contains_key("slugger events: missed relayed events at 4"));
    }

    #[test]
    fn an_open_owner_stops_only_reminders_and_closure_resumes_them_without_a_false_clear() {
        let runs = runs();
        let red = |status: &str| {
            let mut required = line("custody", false, "login unverified");
            required.actor = Some("human-required".into());
            let mut lines = vec![
                line("lanes", true, "ok"),
                line("mail", false, "no answer for 2 h"),
                line("mail", false, "not connected"),
                required,
            ];
            let owners = json!([{"area":"mail","problem":"no answer for 12 min",
                "ref":"ops/mail","status":status,"until":"2099-01-01T00:00:00Z"}]);
            crate::doctor_fleet::mark_owners(&mut lines, &owners, now_ms());
            vec![(member("slugger"), lines)]
        };
        let open = red("open");
        let closed = red("closed");
        let failed = tell(
            "slugger",
            &[member("slugger")],
            &mut open.clone(),
            runs.home.path(),
            Run::default(),
            &|_| open.clone(),
            &|_, _| Err("offline".into()),
        );
        assert_eq!(failed["error"], "offline");
        assert!(!said(runs.home.path()).exists());
        assert_eq!(runs.run(None, &open, &open)["new_red"], 3);
        assert!(runs.sent.borrow()[0].contains("Owner: ops/mail (fleet: open until"));
        assert_eq!(runs.run(None, &closed, &closed)["sent"], false);
        let path = said(runs.home.path());
        let read = || serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap();
        let mut kept = read();
        for record in kept.as_object_mut().unwrap().values_mut() {
            record["at_ms"] = json!(1);
        }
        std::fs::write(&path, kept.to_string()).unwrap();
        assert_eq!(runs.run(None, &open, &open)["new_red"], 1);
        let after = read();
        assert_eq!(after.as_object().unwrap().len(), 3);
        assert_eq!(after["slugger mail: no answer for"]["at_ms"], 1);
        assert_eq!(after["slugger custody: login unverified"]["at_ms"], 1);
        assert!(runs.sent.borrow()[1].contains("still red, not connected"));
        let resumed = runs.run(None, &closed, &closed);
        assert_eq!(resumed["new_red"], 1);
        assert_eq!(resumed["cleared"], 0);
        assert!(runs.sent.borrow()[2].contains("still red, no answer for 2 h"));
        let green = vec![(member("slugger"), vec![line("lanes", true, "ok")])];
        assert_eq!(settled(&runs, &green)["cleared"], 3);
        assert_eq!(runs.run(None, &open, &open)["new_red"], 3);
    }

    #[test]
    fn a_quiet_twin_cannot_hide_an_actionable_first_notice_or_reminder_in_either_order() {
        let mut human = line("mail", false, "no answer for 2 h");
        human.actor = Some("human-required".into());
        let mut owned = line("mail", false, "no answer for 2 h");
        crate::doctor_fleet::mark_owners(
            std::slice::from_mut(&mut owned),
            &json!([{"area":"mail","problem":"no answer for 12 min","ref":"ops/mail",
                "status":"open","until":"2099-01-01T00:00:00Z"}]),
            now_ms(),
        );
        assert!(owned.owner.as_ref().is_some_and(Owner::open));
        let remote = Member {
            ssh: Some("box".into()),
            ..member("one")
        };
        let at = BTreeMap::from([("one mail: no answer for".into(), 0)]);
        let due = peers::SAY_AGAIN.as_millis() as u64;
        for quiet in [human, owned] {
            let mut red = vec![
                (member("one"), vec![quiet]),
                (
                    remote.clone(),
                    vec![line("mail", false, "no answer for 10 min")],
                ),
            ];
            for _ in 0..2 {
                assert!(to_say(&red, &at, due - 1).is_empty());
                for notices in [to_say(&red, &BTreeMap::new(), 0), to_say(&red, &at, due)] {
                    assert_eq!(notices.len(), 1);
                    assert_eq!(notices[0].1.ssh.as_deref(), Some("box"));
                }
                red.reverse();
            }
        }
    }

    #[test]
    fn a_habit_that_cannot_run_is_said_once_until_it_is_fixed() {
        let red = vec![(
            member("one"),
            vec![line(
                HABITS,
                false,
                "the habit `standup` isn't running as written",
            )],
        )];
        let said = to_say(&red, &BTreeMap::new(), 0);
        assert_eq!(said.len(), 1);
        let at = BTreeMap::from([(said[0].0.clone(), 0)]);
        let later = 10 * peers::SAY_AGAIN.as_millis() as u64;
        assert!(to_say(&red, &at, later).is_empty());
    }

    #[test]
    fn a_signed_out_server_clears_only_when_it_says_it_is_signed_in() {
        let key = |server: &str| {
            let says = String::from("signed out");
            (format!("slugger mcp: mcp_signed_out:{server}"), says)
        };
        let told = BTreeMap::from([key("odd"), key("web")]);
        let cleared = |status: &str, sign_ins: Value| {
            let servers = json!([{"name": "odd", "status": status},
                                 {"name": "web", "status": status}]);
            let data = json!({"lanes": {}, "mcp": {"servers": servers, "sign_ins": sign_ins}});
            let lines = crate::doctor_report::lines(&data);
            news(&[(member("slugger"), lines)], &told).1
        };
        // Not started since a restart, and a daemon that didn't answer.
        assert!(cleared("pending", json!({})).is_empty());
        assert!(cleared("connected", Value::Null).is_empty());
        // One that can't say holds back only itself.
        let said = json!({"odd": {"error": "timed out"}, "web": {"authenticated": true}});
        assert_eq!(cleared("connected", said), [key("web").0]);
    }

    #[test]
    fn a_tool_servers_end_date_clears_only_when_the_server_answers_without_it() {
        let key = "slugger mcp: sign_in_ends web".to_string();
        let told = BTreeMap::from([(key.clone(), String::from("ends soon"))]);
        let cleared = |status: &str, sign_ins: Value| {
            let servers = json!([{"name": "web", "status": status}]);
            let mut data = json!({"lanes": {}, "mcp": {"servers": servers, "sign_ins": sign_ins}});
            crate::doctor_report::add_sign_in_ends(&mut data, vec![], vec![], "slugger", 0);
            let lines = crate::doctor_report::lines(&data);
            news(&[(member("slugger"), lines)], &told).1
        };
        assert!(cleared("pending", json!({})).is_empty());
        assert!(cleared("connected", Value::Null).is_empty());
        assert!(cleared("connected", json!({"web": {"error": "timed out"}})).is_empty());
        assert!(cleared("connected", json!({"web": {"authenticated": false}})).is_empty());
        let renewed = json!({"web": {"authenticated": true, "ends_at": null}});
        assert_eq!(cleared("connected", renewed), [key]);
    }

    #[test]
    fn a_server_that_failed_clears_only_once_it_runs_again() {
        let key = "slugger mcp: mcp_server_failed:web".to_string();
        let told = BTreeMap::from([(key.clone(), String::from("isn't running"))]);
        let cleared = |status: &str| {
            let servers = json!([{"name": "web", "status": status}]);
            let lines =
                crate::doctor_report::lines(&json!({"lanes": {}, "mcp": {"servers": servers}}));
            assert!(lines.iter().all(|l| !l.unproven()), "{lines:?}");
            news(&[(member("slugger"), lines)], &told).1
        };
        for waiting in ["configured", "starting", "down"] {
            assert!(cleared(waiting).is_empty(), "{waiting}");
        }
        assert_eq!(cleared("connected"), [key]);
    }

    /// #5395: doctor ran while the daemon was still starting, and told a sign-in about to end as
    /// cleared.
    #[test]
    fn a_tool_servers_red_lines_outlast_a_daemon_that_does_not_answer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("slugger.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
        let told: BTreeMap<String, String> = ["sign_in_ends web", "mcp_signed_out:web"]
            .into_iter()
            .chain(["mcp_server_failed:web"])
            .map(|problem| (format!("slugger mcp: {problem}"), String::from("red")))
            .collect();
        let doctor = |servers: Value| {
            let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
            let config = json!({"name": "slugger", "outward": lane, "inner": lane, "desk": false,
                "mcpServers": servers});
            std::fs::write(root.join("agent.json"), config.to_string()).unwrap();
            let daemon = ouro_daemon::Daemon::open(&root).unwrap();
            let sign_ins = ouro_providers::BuildContext {
                transport: std::sync::Arc::new(ouro_providers::FakeTransport::new()),
                clock: std::sync::Arc::new(ouro_core::ManualClock::new(1_000)),
                sink: std::sync::Arc::new(ouro_core::telemetry::NullSink),
            };
            let data = crate::doctor_report::report_with(
                None,
                &daemon,
                "slugger",
                true,
                crate::doctor_report::ProviderChecks {
                    offers: |_: &ouro_daemon::Daemon| vec![],
                    ask_models: |_: &ouro_daemon::Daemon| vec![],
                    sign_ins: &sign_ins,
                },
                &|_, _| Err(crate::doctor_build::NoAnswer::NotNow("offline".into())),
                &|_, _| (),
            );
            crate::doctor_report::lines(&data)
        };
        let cleared = |lines: Vec<Line>| {
            assert!(lines.iter().any(|l| l.area == "lanes"), "{lines:?}");
            news(&[(member("slugger"), lines)], &told).1
        };
        // The second entry can't be read, which is no news of its server either.
        for web in [
            json!({"command": "no-such-program"}),
            json!({"command": ""}),
        ] {
            let lines = doctor(json!({"web": web}));
            let line = lines.iter().find(|l| l.area == "mcp").unwrap();
            assert!(line.unproven() && line.says.contains("`web`"), "{line:?}");
            assert!(cleared(lines).is_empty());
        }
        // An agent without tool servers, or with them switched off, has nothing left to ask.
        for none in [json!({}), json!({"web": {"command": "", "disabled": true}})] {
            let lines = doctor(none);
            assert!(lines.iter().all(|l| l.area != "mcp"), "{lines:?}");
            assert_eq!(cleared(lines).len(), told.len());
        }
    }

    /// #5366: these areas come only from the running daemon.
    #[test]
    fn what_only_the_daemon_can_say_stays_told_until_it_answers_in_full() {
        let full = json!({"mcp_servers": {"servers": [{"name": "desk", "connected": true}]}});
        let health = json!({"status": "ok", "senses": []});
        let areas = [
            "build", "copilot", "desk", "lanes", "macos", "turns", "waiting",
        ];
        let told: BTreeMap<String, String> = areas
            .into_iter()
            .chain(["work"])
            .map(|area| format!("slugger {area}: it was broken"))
            // Another problem of an area that is only partly unread.
            .chain(["slugger copilot: it ends soon".to_string()])
            .map(|key| (key, "red".to_string()))
            .collect();
        let cleared = |status: Option<Value>| {
            let mut data = json!({"lanes": {}, "desk": {"version": "1", "skills": 1,
                "servers": status.as_ref().map(|s| &s["mcp_servers"]["servers"])}});
            let unsettled = ["lanes", "copilot: it was broken"].map(String::from);
            crate::doctor_report::add_unasked(status.as_ref(), &unsettled, &mut data);
            news(
                &[(member("slugger"), crate::doctor_report::lines(&data))],
                &told,
            )
            .1
        };
        let mac = cfg!(target_os = "macos");
        for partial in [None, Some(health)] {
            let cleared = cleared(partial);
            assert!(cleared.contains(&"slugger work: it was broken".to_string()));
            assert!(cleared.contains(&"slugger copilot: it ends soon".to_string()));
            assert_eq!(cleared.len(), if mac { 2 } else { 3 }, "{cleared:?}");
        }
        assert_eq!(cleared(Some(full)).len(), told.len());
    }

    #[test]
    fn the_agent_hears_what_doctor_repaired_though_nothing_is_red() {
        let runs = runs();
        let habit = "added frontmatter to habits/x.md (title \"X\", status: paused)";
        let green = vec![(member("slugger"), vec![line("lanes", true, "ok")])];
        let mut mended = green.clone();
        mended[0].1.push(line(REPAIRED, true, habit));
        assert_eq!(runs.run(None, &mended, &green)["sent"], true);
        assert_eq!(runs.run(None, &green, &green)["sent"], false);
        assert_eq!(
            runs.sent.borrow().as_slice(),
            [format!(
                "Doctor repaired this by itself:\n- {habit}\nThe whole picture: `ouro-v2 doctor --agent slugger`."
            )]
        );
    }

    #[test]
    fn a_dark_peer_has_woken_the_agent_already_and_another_one_clears_nothing() {
        let runs = runs();
        for dark in ["dark: Butler", "dark: Butler, Ouroboros"] {
            let mut peers = line("peers", false, dark);
            peers.problem = Some(PEER_DARK.into());
            let found = vec![(member("slugger"), vec![line("lanes", true, "ok"), peers])];
            let did = runs.run(None, &found, &found);
            assert_eq!(
                (&did["new_red"], &did["cleared"]),
                (&json!(0), &json!(0)),
                "{did}"
            );
        }
        // Doctor didn't tell it, so it can't say when the agent was told.
        let green = vec![(member("slugger"), vec![line("lanes", true, "ok")])];
        assert_eq!(settled(&runs, &green)["cleared"], 1);
        let sent = runs.sent.borrow();
        let says = "- slugger peers: no longer listed. Doctor last noted it at ";
        assert!(sent[0].contains(says), "{}", sent[0]);
    }

    #[test]
    fn a_failed_send_leaves_what_was_told_as_it_was_and_as_old() {
        let runs = runs();
        let found = |area: &str| vec![(member("slugger"), vec![line(area, false, "is off")])];
        runs.run(None, &found("mail"), &found("mail"));
        let path = said(runs.home.path());
        let long_ago = SystemTime::now() - std::time::Duration::from_secs(3600);
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(long_ago).unwrap();
        let state = || {
            let at = std::fs::metadata(&path).unwrap().modified().unwrap();
            (std::fs::read_to_string(&path).unwrap(), at)
        };
        let before = state();
        let root = member("slugger").local_root(Some(runs.home.path()));
        let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        let both = [found("mail"), found("voice")].concat();
        let did = tell(
            "slugger",
            &[member("slugger")],
            &mut both.clone(),
            runs.home.path(),
            Run::default(),
            &|_| both.clone(),
            &|text, key| {
                // A run that starts during the turn finds it told.
                assert!(state().0.contains("voice"));
                store
                    .record_inbound(
                        &ouro_arc::InboundEvent {
                            transport: "mcp",
                            idempotency_key: key,
                            payload: &json!({"session":"mcp:local:doctor","message":text}),
                        },
                        7,
                    )
                    .unwrap();
                store.begin_turn(key, 3, 7).unwrap();
                assert!(
                    arrived(&root, key),
                    "an interrupted, unfailed delivery still counts"
                );
                store.note_turn_step(key, "v2-0.0.1").unwrap();
                store.fail_turn(key, "the turn failed", 3).unwrap();
                if arrived(&root, key) {
                    Ok(())
                } else {
                    Err("the turn failed".into())
                }
            },
        );
        assert_eq!(did["error"], "the turn failed");
        assert_eq!(state(), before);
    }

    #[test]
    fn a_red_that_words_itself_anew_or_that_only_one_look_could_read_is_still_sent() {
        let of = |area: &str, says: &str| vec![(member("slugger"), vec![line(area, false, says)])];
        let silent = of("doctor", "no answer in 90 s");
        for (first, second, sent) in [
            (of("lanes", "timed out"), of("lanes", "refused"), "refused"),
            (silent.clone(), of("mail", "mail is off"), "mail is off"),
            (of("mail", "mail is off"), silent.clone(), "mail is off"),
            (silent.clone(), silent, "no answer in 90 s"),
        ] {
            let runs = runs();
            assert_eq!(runs.run(None, &first, &second)["new_red"], 1);
            assert!(runs.sent.borrow()[0].contains(sent));
        }
        // Both ran out of time: the second stands only if it got as far as the first.
        let cut = |mail: bool, got_to: u64| {
            let stopped = Line {
                got_to,
                ..line("doctor", false, "slow")
            };
            let mail = line("mail", mail, "mail is off");
            vec![(member("slugger"), vec![mail, stopped])]
        };
        for (second, sent) in [
            (cut(true, 5), 1),
            (cut(true, 4), 2),
            (cut(false, 5), 2),
            (of("doctor", "slow"), 2),
        ] {
            assert_eq!(runs().run(None, &cut(false, 5), &second)["new_red"], sent);
        }
        // A whole first look stands, whatever one cut short says.
        let whole = of("mail", "mail is off");
        assert_eq!(runs().run(None, &whole, &cut(true, 5))["new_red"], 1);
        // Two entries of one name are two agents: each keeps its own lines.
        let there = Member {
            ssh: Some("box".into()),
            ..member("slugger")
        };
        let mut both = of("copies", "alone here");
        both.push((there, vec![line("a2a", false, "a2a is off")]));
        let runs = runs();
        assert_eq!(runs.run(None, &both, &both)["new_red"], 2);
    }

    #[test]
    fn a_preopening_confirmation_keeps_findings_from_an_earlier_bundle_scan() {
        let limit = Duration::from_secs(210);
        let scanned = json!({
            "checking": "what it can repair in its senses",
            "found": null,
            "scanned": [{"severity": "warning", "code": "state_permissions_loose",
                "message": "others can read state", "repair": "make it private",
                "actor": "agent-runnable"}],
            "repaired": ["created state/media"]
        });
        let first = crate::doctor_progress::ran_out(
            "slugger",
            limit,
            Some((scanned, Duration::ZERO)),
            None,
        );
        let second = crate::doctor_progress::ran_out("slugger", limit, None, None);
        let runs = runs();
        let did = runs.run(
            None,
            &[(member("slugger"), first)],
            &[(member("slugger"), second)],
        );
        assert_eq!(did["new_red"], 2);
        assert!(runs.sent.borrow()[0].contains("others can read state"));
    }

    #[test]
    fn after_a_restart_what_has_not_started_is_one_line_and_what_stays_red_is_sent_next() {
        let runs = runs();
        let away = Member {
            ssh: Some("box".into()),
            ..member("ouroboros")
        };
        let of = |up: bool, vault: bool| {
            vec![
                (
                    member("slugger"),
                    vec![
                        line("lanes", true, "ok"),
                        line("mail", up, "the daemon isn't running"),
                        line("voice", up, "the daemon isn't running"),
                    ],
                ),
                (
                    away.clone(),
                    vec![line("lanes", true, "ok"), line("a2a", vault, "a2a is off")],
                ),
                (member(INFRA), vec![line("vault", vault, "no answer")]),
            ]
        };
        let green = of(true, true);
        // A Mac that was up before the first run ever isn't one that just restarted.
        runs.run(Some(1), &green, &green);
        let boot = now_ms() + 60_000;
        let did = runs.run(Some(boot), &of(false, false), &of(false, false));
        assert_eq!(
            (&did["starting"], &did["new_red"]),
            (&json!(3), &json!(1)),
            "{did}"
        );
        {
            let sent = runs.sent.borrow();
            assert_eq!(sent.len(), 1);
            let at = ouro_arc::format_iso8601_utc(boot);
            assert!(
                sent[0].contains(&format!("this Mac restarted at {at}.")),
                "{}",
                sent[0]
            );
            assert!(
                sent[0].contains("slugger mail, slugger voice, infra vault."),
                "{}",
                sent[0]
            );
            assert!(!sent[0].contains("the daemon isn't running"), "{}", sent[0]);
            // Another machine's fault isn't this restart's.
            assert!(
                sent[0].contains("- ouroboros a2a: a2a is off"),
                "{}",
                sent[0]
            );
        }
        // The next run, with the restart behind it: what came up says nothing, the rest is red.
        let did = runs.run(Some(now_ms() - 60_000), &of(true, false), &of(true, false));
        assert_eq!(
            (&did["starting"], &did["new_red"]),
            (&json!(0), &json!(1)),
            "{did}"
        );
        let sent = runs.sent.borrow();
        assert_eq!(sent.len(), 2);
        assert!(sent[1].contains("- infra vault: no answer"), "{}", sent[1]);
        assert!(!sent[1].contains("restarted"), "{}", sent[1]);
    }

    /// The `infra mail-mx` line when the newest probe says `says`, `Some(true)` when it passed and
    /// `None` when GitHub couldn't be asked, beside a service that is called `doctor`.
    fn mail_mx(passed: Option<bool>, says: &str) -> Read {
        let mut mail = line("mail-mx", passed != Some(false), says);
        mail.unread = passed.is_none();
        vec![(member(INFRA), vec![line("doctor", true, "answers"), mail])]
    }

    fn runs() -> Runs {
        Runs {
            home: tempfile::tempdir().unwrap(),
            sent: Default::default(),
            probe: Default::default(),
            read_ms: Default::default(),
            copies: Default::default(),
            no_shell: Default::default(),
        }
    }

    #[test]
    fn a_turn_without_a_shell_is_told_where_a_command_can_run() {
        let red = |actor: &str| {
            let mut red = line("desk", false, "a plugin is missing");
            red.fix = Some("run `ouro-v2 up`".into());
            red.actor = Some(actor.into());
            vec![(member("slugger"), vec![red])]
        };
        let told = |why: Option<&str>, actor: &str| {
            let runs = runs();
            *runs.no_shell.borrow_mut() = why.map(str::to_string);
            let did = runs.run(None, &red(actor), &red(actor));
            assert_eq!(did["sent"], true, "{did}");
            let text = runs.sent.borrow()[0].clone();
            assert!(text.contains("run `ouro-v2 up`"), "{text}");
            text
        };
        let why = "landlock: the kernel reports no usable ABI";
        let text = told(Some(why), "agent-runnable");
        let (note, lines) = text.split_once("\n- slugger desk").unwrap();
        assert!(
            note.contains("This turn has no shell") && note.contains(why),
            "{text}"
        );
        assert!(note.contains("`family_request`"), "{text}");
        assert!(!lines.contains("has no shell"), "{text}");
        let year = &ouro_arc::format_iso8601_utc(now_ms())[..5];
        assert!(note.contains(&format!("`{year}")), "{text}");
        for person in ["human-required", "human-choice"] {
            assert!(!told(Some(why), person).contains("no shell"), "{person}");
        }
        assert!(!told(None, "agent-runnable").contains("no shell"));
    }

    #[test]
    fn frequent_unprobed_tells_do_not_postpone_the_dead_backup() {
        for scheduled_probe in [false, true] {
            let runs = runs();
            let root = member("slugger").local_root(Some(runs.home.path()));
            let green = vec![(member("slugger"), vec![line("lanes", true, "ok")])];
            let report = json!({"data": {"lanes": {}, "senses": [
                    {"sense": "telegram", "ok": true, "says": "connected"}],
                "probe": {"lanes": [{"lane": "outward", "provider": "made-up", "model": "model", "fallback": true}]},
                "diagnostics": [{"severity": "error", "code": "lane_model_unanswered",
                    "message": "backup made-up/model did not answer"}]}});
            let red = vec![(
                member("slugger"),
                crate::doctor_fleet::lines_of_outcome(&member("slugger"), &report),
            )];
            let mut watch = peers::OwnDoctorWatch::default();
            let mut own_probes = 0;
            let start = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
            let probe = |now| {
                runs.probe.set(true);
                runs.run(None, &red, &red);
                std::fs::File::options()
                    .write(true)
                    .open(peers::doctor_probed(&root))
                    .unwrap()
                    .set_modified(now)
                    .unwrap();
            };
            for minute in 0..=120 {
                let now = start + std::time::Duration::from_secs(minute * 60);
                if minute % 15 == 0 {
                    if scheduled_probe {
                        probe(now);
                    } else {
                        runs.probe.set(false);
                        assert_eq!(runs.run(None, &green, &green)["cleared"], 0);
                    }
                }
                if watch.check(&root, now) {
                    own_probes += 1;
                    probe(now);
                }
            }
            if scheduled_probe {
                assert_eq!(own_probes, 0);
            } else {
                assert!(own_probes > 0, "the dead backup was never asked");
            }
            assert_eq!(runs.sent.borrow().len(), 1);
            assert!(runs.sent.borrow()[0].contains("made-up/model"));
        }
    }

    #[test]
    fn repeating_what_a_probe_told_does_not_let_an_unprobed_run_clear_it() {
        let runs = runs();
        let red = vec![(
            member("slugger"),
            vec![
                line("lanes", true, "ok"),
                line("telegram", false, "no answer"),
            ],
        )];
        let green = vec![(member("slugger"), vec![line("lanes", true, "ok")])];
        runs.probe.set(true);
        assert_eq!(runs.run(None, &red, &red)["new_red"], 1);
        age(&runs, 2 * peers::SAY_AGAIN.as_millis() as u64);
        runs.probe.set(false);
        assert_eq!(runs.run(None, &red, &red)["new_red"], 1);
        assert_eq!(runs.run(None, &green, &green)["cleared"], 0);
        runs.probe.set(true);
        assert_eq!(settled(&runs, &green)["cleared"], 1);
    }

    #[test]
    fn only_a_recorded_own_probe_that_could_be_told_advances_the_watch() {
        let runs = runs();
        let root = member("slugger").local_root(Some(runs.home.path()));
        runs.probe.set(true);
        let incomplete = vec![(member("slugger"), vec![line("doctor", false, "no report")])];
        runs.run(None, &incomplete, &incomplete);
        assert!(!peers::doctor_probed(&root).exists());

        let mut backup = line("lanes", false, "backup did not answer");
        backup.probed = true;
        let red = vec![(member("slugger"), vec![backup])];
        let mut found = red.clone();
        let did = tell(
            "slugger",
            &[member("slugger")],
            &mut found,
            runs.home.path(),
            Run {
                probe: true,
                read_ms: now_ms(),
                ..Run::default()
            },
            &|_| red.clone(),
            &|_, _| Err("send failed".into()),
        );
        assert_eq!(did["error"], "send failed");
        assert!(!peers::doctor_probed(&root).exists());
        assert_eq!(runs.run(None, &red, &red)["sent"], true);
        assert!(peers::doctor_probed(&root).exists());
    }

    #[test]
    fn a_peer_warning_handled_elsewhere_does_not_hide_a_completed_own_probe() {
        let runs = runs();
        runs.probe.set(true);
        let root = member("slugger").local_root(Some(runs.home.path()));
        let events = root.join("state/events");
        std::fs::create_dir_all(&events).unwrap();
        let now = now_ms();
        let heard = json!({"read_ms":now, "warnings":{
            (peers::warning_id("other", "mail: down")):now
        }});
        std::fs::write(events.join("peer-doctor-heard.json"), heard.to_string()).unwrap();
        let mut own = line("lanes", true, "answered");
        own.probed = true;
        let fleet = vec![
            (member("slugger"), vec![own]),
            (
                Member {
                    ssh: Some("box".into()),
                    ..member("other")
                },
                vec![line("lanes", true, "ok"), line("mail", false, "down")],
            ),
        ];
        let did = runs.run(None, &fleet, &fleet);
        assert_eq!(did["sent"], false);
        assert_eq!(did["recorded"], true);
        assert!(peers::doctor_probed(&root).exists());
        let mut green = fleet.clone();
        green[1].1[1].ok = true;
        assert_eq!(runs.run(None, &green, &green)["sent"], false);
        assert_eq!(runs.run(None, &fleet, &fleet)["new_red"], 1);
        assert!(runs.sent.borrow()[0].contains("other mail: down"));
    }

    #[test]
    fn a_probe_mark_write_failure_is_reported_with_or_without_a_new_notice() {
        for already_told in [false, true] {
            let runs = runs();
            let root = member("slugger").local_root(Some(runs.home.path()));
            let mut backup = line("lanes", false, "backup did not answer");
            backup.probed = true;
            let red = vec![(member("slugger"), vec![backup])];
            if already_told {
                assert_eq!(runs.run(None, &red, &red)["sent"], true);
            }
            std::fs::create_dir_all(peers::doctor_probed(&root)).unwrap();
            runs.probe.set(true);
            let did = runs.run(None, &red, &red);
            assert_eq!(did["sent"], !already_told);
            assert_eq!(did["recorded"], false);
            assert!(
                did["error"]
                    .as_str()
                    .unwrap()
                    .contains("cannot record completed doctor probe:")
            );
            assert_eq!(runs.sent.borrow().len(), 1);
        }
    }

    const FAILED: &str =
        "the newest mx-probe.yml run (2026-12-27T05:30:00Z) failure: https://run/1";

    #[test]
    fn a_failed_probe_stays_told_until_one_passes() {
        let runs = runs();
        let failed = mail_mx(Some(false), FAILED);
        let refused = mail_mx(None, "couldn't check: GitHub gave no run (HTTP 503)");
        // Refused from the start, it wakes nobody.
        assert_eq!(runs.run(None, &refused, &refused)["sent"], false);
        // Refused only on the second look, what the first one read stands.
        assert_eq!(runs.run(None, &failed, &refused)["new_red"], 1);
        let quiet = |found: &Read| {
            let did = runs.run(None, found, found);
            assert_eq!(
                (&did["sent"], &did["cleared"]),
                (&json!(false), &json!(0)),
                "{did}"
            );
        };
        quiet(&refused);
        quiet(&failed);
        // Red for another reason, it is told, and "cleared" isn't said of the first.
        let mut unreadable = mail_mx(Some(false), "couldn't check: Not Found (HTTP 404)");
        unreadable[0].1[1].unread = true;
        let did = runs.run(None, &unreadable, &unreadable);
        assert_eq!(
            (&did["new_red"], &did["cleared"]),
            (&json!(1), &json!(0)),
            "{did}"
        );
        let passed = mail_mx(Some(true), "succeeded");
        assert_eq!(settled(&runs, &passed)["cleared"], 2);
    }

    #[test]
    fn a_pass_read_before_the_failure_was_told_does_not_clear_it() {
        let runs = runs();
        let before = now_ms() - 60_000;
        let failed = mail_mx(Some(false), FAILED);
        assert_eq!(runs.run(None, &failed, &failed)["new_red"], 1);
        let passed = mail_mx(Some(true), "succeeded");
        // Read before another run told of the failure.
        runs.read_ms.set(Some(before));
        assert_eq!(runs.run(None, &passed, &passed)["cleared"], 0);
        runs.read_ms.set(None);
        assert_eq!(settled(&runs, &passed)["cleared"], 1);
    }

    #[test]
    fn what_an_older_version_told_is_not_told_again_and_keeps_its_time() {
        let runs = runs();
        let path = said(runs.home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // As v2-alpha.121 kept it, an hour ago.
        let key = "infra mail-mx: the newest mx-probe.yml run failure:";
        let told_ms = now_ms() - 3_600_000;
        let kept = json!({key: {"says": format!("infra mail-mx: {FAILED}"), "at_ms": told_ms, "probe": false}});
        std::fs::write(&path, kept.to_string()).unwrap();
        let later = "the newest mx-probe.yml run (2026-12-27T06:00:00Z) failure: https://run/2";
        for found in [mail_mx(Some(false), later), mail_mx(None, "couldn't check")] {
            assert_eq!(runs.run(None, &found, &found)["sent"], false);
            let now: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(now, kept);
        }
    }

    #[test]
    fn a_vault_backup_an_older_version_told_of_is_neither_repeated_nor_cleared() {
        // As v2-2.0.4 worded each, and the problem it is now.
        for (says, problem) in [
            (
                "whether the agent's vault holds the `m2` credential is unknown: the vault is locked",
                "`m2` vault backup",
            ),
            (
                "v2 couldn't read the agent's vault, so whether it holds the `m2` credential is unknown",
                "`m2` vault backup",
            ),
            (
                "the `m2` credential has no copy in the vault v2 reads",
                "`m2` vault backup missing",
            ),
            (
                "the `m2` credential has no copy in the agent's vault: `providers/m2` is missing",
                "`m2` vault backup missing",
            ),
            (
                "the agent's vault holds a copy of the `m2` credential (`providers/m2`), but v2 doesn't read that provider's from there",
                "`m2` vault backup untested",
            ),
            (
                "the `m2` credential can't be backed up to a vault: agent.json names no vault for this agent",
                "`m2` vault backup without a vault",
            ),
        ] {
            let found = |ok: bool, problem: &str| {
                let mut custody = line("custody", ok, says);
                custody.problem = Some(problem.into());
                vec![(
                    member("slugger"),
                    vec![line("lanes", true, "answered"), custody],
                )]
            };
            let runs = runs();
            runs.probe.set(true);
            let path = said(runs.home.path());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let old = format!("slugger {}", peers::problem("custody", None, says));
            let was = json!({"says": format!("slugger custody: {says}"), "at_ms": now_ms() - 3_600_000, "probe": true});
            std::fs::write(&path, json!({old: was.clone()}).to_string()).unwrap();

            let red = found(false, problem);
            let did = runs.run(None, &red, &red);
            assert_eq!(did["sent"], false, "{says}: {did}");
            let now: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(now, json!({format!("slugger custody: {problem}"): was}));

            let green = found(true, "something else");
            let did = settled(&runs, &green);
            assert_eq!(did["cleared"], 1, "{says}: {did}");
        }
    }

    #[test]
    fn migrating_a_backup_keeps_login_and_expiry_warnings_independent() {
        let says = "v2 couldn't read the agent's vault, so whether it holds the `github-copilot` credential is unknown";
        let found = |backup_ok, login_ok, end_ok| {
            let mut backup = line("custody", backup_ok, says);
            backup.problem = Some("`github-copilot` vault backup".into());
            backup.unread = !backup_ok;
            let mut login = line("custody", login_ok, "login keychain needs checking");
            login.problem = Some("login_keychain_at_restart".into());
            let mut end = line("copilot", end_ok, "the sign-in ends");
            end.problem = Some(format!("{}github-copilot", peers::SIGN_IN_ENDS));
            end.ends_ms = (!end_ok).then_some(10_000);
            vec![(
                member("slugger"),
                vec![line("lanes", true, "answered"), backup, login, end],
            )]
        };
        let runs = runs();
        runs.probe.set(true);
        let path = said(runs.home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let red = found(false, false, false);
        let old = format!("slugger {}", peers::problem("custody", None, says));
        let backup_key = key("slugger", &red[0].1[1]);
        let login_key = key("slugger", &red[0].1[2]);
        let end_key = key("slugger", &red[0].1[3]);
        let at = now_ms() - 3_600_000;
        let backup =
            json!({"says": format!("slugger custody: {says}"), "at_ms": at, "probe": true});
        let login = json!({"says": "slugger custody: login keychain needs checking", "at_ms": at, "probe": true});
        let end = json!({"says": "slugger copilot: the sign-in ends", "at_ms": at, "probe": true, "ends_ms": 10_000, "quiet": null});
        std::fs::write(
            &path,
            json!({old: backup.clone(), login_key.clone(): login.clone(), end_key.clone(): end.clone()}).to_string(),
        )
        .unwrap();
        assert_eq!(runs.run(None, &red, &red)["sent"], false);
        let kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            kept,
            json!({backup_key: backup, login_key.clone(): login, end_key.clone(): end})
        );
        let migrated = kept;

        for (state, remaining) in [
            (
                found(true, false, false),
                vec![login_key.clone(), end_key.clone()],
            ),
            (found(true, true, false), vec![end_key]),
            (found(true, true, true), Vec::new()),
        ] {
            // Only the backup has to stay green first.
            let did = if remaining.len() == 2 {
                settled(&runs, &state)
            } else {
                runs.run(None, &state, &state)
            };
            assert_eq!(did["cleared"], 1);
            let kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let keys: Vec<_> = kept.as_object().unwrap().keys().cloned().collect();
            let mut expected = remaining;
            expected.sort();
            assert_eq!(keys, expected);
            for key in expected {
                assert_eq!(kept[&key], migrated[&key]);
            }
        }
    }

    #[test]
    fn a_service_called_doctor_does_not_swallow_the_second_look_at_another() {
        let runs = runs();
        let failed = mail_mx(Some(false), FAILED);
        let passed = mail_mx(Some(true), "succeeded");
        assert_eq!(runs.run(None, &failed, &passed)["sent"], false);
        // Red itself, it says nothing of a service that only the second look finds red.
        let mut only_doctor = passed.clone();
        only_doctor[0].1[0] = line("doctor", false, "no answer");
        let mut both = failed;
        both[0].1[0] = line("doctor", false, "no answer");
        assert_eq!(runs.run(None, &only_doctor, &both)["new_red"], 1);
    }

    #[test]
    fn a_line_that_clears_and_soon_comes_back_red_for_the_same_problem_is_one_turn() {
        let runs = runs();
        let (red, green) = (mail(Some("off")), mail(None));
        assert_eq!(turns(&runs, 0, &red), 1);
        // The gaps seen were between 25 minutes and 2 hours.
        for (later, found) in [
            (30 * MINUTE, &green),
            (25 * MINUTE, &red),
            (30 * MINUTE, &green),
            (2 * HOUR, &red),
        ] {
            assert_eq!(turns(&runs, later, found), 0, "{:?}", runs.sent.borrow());
        }
    }

    #[test]
    fn another_problem_on_a_line_that_comes_and_goes_is_told_at_once() {
        let runs = runs();
        assert_eq!(turns(&runs, 0, &mail(Some("off"))), 1);
        assert_eq!(turns(&runs, 30 * MINUTE, &mail(None)), 0);
        assert_eq!(turns(&runs, 30 * MINUTE, &mail(Some("refused"))), 1);
        assert!(runs.sent.borrow()[1].contains("- slugger mail: refused"));
    }

    #[test]
    fn a_red_after_a_long_quiet_spell_is_told_at_once() {
        for heard_it_cleared in [true, false] {
            let runs = runs();
            let (red, green) = (mail(Some("off")), mail(None));
            assert_eq!(turns(&runs, 0, &red), 1);
            assert_eq!(turns(&runs, 30 * MINUTE, &green), 0);
            if heard_it_cleared {
                assert_eq!(turns(&runs, 3 * HOUR, &green), 1);
                assert!(runs.sent.borrow()[1].contains("slugger mail: green now"));
            }
            assert_eq!(turns(&runs, 4 * HOUR, &red), 1);
            let sent = runs.sent.borrow();
            let last = sent.last().unwrap();
            assert!(
                last.contains("- slugger mail: ") && !last.contains("still red"),
                "{last}"
            );
        }
    }

    #[test]
    fn another_message_that_waits_is_told_however_soon_after_the_last_one() {
        let sense = |code: &str, says: &str| json!({"senses": [{"sense": "mail", "ok": false, "code": code, "says": says}]});
        let finding = |code: &str, says: &str| {
            json!({"self_healing": {}, "diagnostics": [{"severity": "warning", "code": code,
                "actor": "agent-runnable", "message": says}]})
        };
        let reported = |says: &str| sense("sense_reports_error", says);
        for (area, data) in [
            (
                "mail",
                sense(
                    "sense_message_unanswered",
                    "the latest message came in 12 min ago and has no reply; no turn started for it",
                ),
            ),
            (
                "mail",
                sense(
                    "sense_sends_unconfirmed",
                    "1 reply was sent with no delivery receipt, so people may not have them",
                ),
            ),
            (
                "mail",
                sense(
                    "sense_model_rejected",
                    "connected, but the model provider refuses the agent's sign-in, so messages are taken in and go unanswered",
                ),
            ),
            (
                "mail",
                reported("3 mail sends failed in a row, so people aren't getting replies"),
            ),
            (
                "mail",
                reported(
                    "3 sends to Teams failed in a row, so people on Teams aren't hearing back (last error: 502)",
                ),
            ),
            (
                "work",
                finding(
                    "outbound_send_unresolved",
                    "1 outbound send(s) were attempted more than 5 min ago and never got a receipt",
                ),
            ),
            (
                "work",
                finding(
                    "turn_stuck",
                    "1 turn(s) from senses have been incomplete for more than 10 min (the oldest for 12 min)",
                ),
            ),
            (
                "imessage",
                finding(
                    "imessage_send_failing",
                    "sense-imessage has 1 consecutive outbound send failure(s)",
                ),
            ),
        ] {
            let mut red = mail(None);
            red[0].1.truncate(1);
            let lines = crate::doctor_report::lines(&data).into_iter();
            red[0].1.extend(lines.filter(|l| l.area == area));
            let mut green = red.clone();
            green[0].1[1] = line(area, true, "fine");
            let runs = runs();
            assert_eq!(turns(&runs, 0, &red), 1);
            assert_eq!(turns(&runs, 30 * MINUTE, &green), 0);
            assert_eq!(turns(&runs, 30 * MINUTE, &red), 1);
            let again = format!("- slugger {area}: red again after it was green at ");
            assert!(runs.sent.borrow()[1].contains(&again));
        }
    }

    #[test]
    fn a_green_read_before_the_line_came_back_does_not_undo_that() {
        let runs = runs();
        let (red, green) = (mail(Some("off")), mail(None));
        assert_eq!(turns(&runs, 0, &red), 1);
        assert_eq!(turns(&runs, HOUR, &green), 0);
        assert_eq!(turns(&runs, HOUR, &red), 0);
        runs.read_ms.set(Some(now_ms() - MINUTE));
        assert_eq!(turns(&runs, 0, &green), 0);
        let kept: Value =
            serde_json::from_slice(&std::fs::read(said(runs.home.path())).unwrap()).unwrap();
        let mail = &kept["slugger mail: off"];
        assert_eq!(
            (&mail["reds"], &mail["green_ms"]),
            (&json!(2), &Value::Null)
        );
    }

    #[test]
    fn a_peer_that_goes_dark_again_has_woken_the_agent_already() {
        let runs = runs();
        let peers = |ok: bool| {
            let mut found = mail(None);
            let mut peers = line("peers", ok, if ok { "both answer" } else { "dark: peer" });
            peers.problem = (!ok).then(|| PEER_DARK.into());
            found[0].1.push(peers);
            found
        };
        assert_eq!(turns(&runs, 0, &peers(false)), 0);
        for _ in 0..3 {
            assert_eq!(turns(&runs, HOUR, &peers(true)), 0);
            assert_eq!(turns(&runs, HOUR, &peers(false)), 0);
        }
        assert_eq!(turns(&runs, HOUR, &peers(true)), 0);
        assert_eq!(turns(&runs, 4 * HOUR, &peers(false)), 0);
        assert_eq!(turns(&runs, 6 * HOUR, &peers(false)), 1);
    }

    #[test]
    fn a_line_that_came_back_while_a_notice_failed_is_not_red_again_later() {
        let runs = runs();
        assert_eq!(turns(&runs, 0, &mail(Some("off"))), 1);
        assert_eq!(turns(&runs, HOUR, &mail(None)), 0);
        age(&runs, HOUR);
        let mut both = mail(Some("off"));
        both[0].1.push(line("voice", false, "voice is off"));
        let did = tell(
            "slugger",
            &[member("slugger")],
            &mut both.clone(),
            runs.home.path(),
            Run {
                read_ms: now_ms(),
                ..Run::default()
            },
            &|_| both.clone(),
            &|_, _| Err("it waits for a credential".into()),
        );
        assert_eq!(did["new_red"], 1);
        // Red ever since, and `voice` has recovered.
        assert_eq!(turns(&runs, 3 * HOUR, &mail(Some("off"))), 0);
    }

    #[test]
    fn a_red_only_the_second_look_sees_has_come_back() {
        let runs = runs();
        let with = |mail_is: Option<&str>, voice: bool| {
            let mut found = mail(mail_is);
            found[0].1.push(line("voice", voice, "voice is off"));
            found
        };
        assert_eq!(turns(&runs, 0, &with(Some("off"), true)), 1);
        assert_eq!(turns(&runs, HOUR, &with(None, true)), 0);
        age(&runs, HOUR);
        // Another line's red is why there is a second look.
        let did = runs.run(None, &with(None, false), &with(Some("off"), false));
        assert_eq!(did["new_red"], 1);
        assert_eq!(turns(&runs, 3 * HOUR, &with(Some("off"), false)), 0);
    }

    #[test]
    fn only_a_probe_says_that_what_a_probe_told_stayed_green() {
        let runs = runs();
        let (red, green) = (mail(Some("off")), mail(None));
        runs.probe.set(true);
        assert_eq!(turns(&runs, 0, &red), 1);
        assert_eq!(turns(&runs, HOUR, &green), 0);
        runs.probe.set(false);
        assert_eq!(turns(&runs, 4 * HOUR, &green), 0);
        runs.probe.set(true);
        assert_eq!(turns(&runs, 0, &green), 1);
    }

    #[test]
    fn a_red_only_the_first_look_sees_has_not_come_back() {
        let runs = runs();
        let (red, green) = (mail(Some("off")), mail(None));
        assert_eq!(turns(&runs, 0, &red), 1);
        assert_eq!(turns(&runs, HOUR, &green), 0);
        runs.run(None, &red, &green);
        age(&runs, 3 * HOUR);
        assert_eq!(runs.run(None, &green, &green)["cleared"], 1);
        assert!(!runs.sent.borrow()[1].contains("turned red"));
    }

    #[test]
    fn a_failed_service_is_kept_with_its_latest_failure_and_only_while_it_fails() {
        let runs = runs();
        let root = member("slugger").local_root(Some(runs.home.path()));
        let failed = mail_mx(Some(false), FAILED);
        runs.run(None, &failed, &failed);
        assert_eq!(infra_told(&root).len(), 1);
        let passed = mail_mx(Some(true), "succeeded");
        runs.run(None, &passed, &passed);
        assert!(infra_told(&root).is_empty());
        let later = FAILED.replace("T05:30", "T07:30");
        let failed = mail_mx(Some(false), &later);
        assert_eq!(turns(&runs, HOUR, &failed), 0);
        let told = infra_told(&root);
        assert!(
            told.values().all(|says| says.contains("T07:30")),
            "{told:?}"
        );
        assert_eq!(told.len(), 1);
        // Those words are from when it came back, which is later than when it was told.
        assert_eq!(turns(&runs, HOUR, &passed), 0);
        assert_eq!(turns(&runs, 3 * HOUR, &passed), 1);
        let last = runs.sent.borrow()[1].clone();
        assert!(
            last.contains("It turned red 2 times. You were first told at "),
            "{last}"
        );
    }

    #[test]
    fn a_line_that_stays_red_is_said_again_after_six_hours_though_it_once_came_back() {
        let runs = runs();
        let (red, green) = (mail(Some("off")), mail(None));
        assert_eq!(turns(&runs, 0, &red), 1);
        assert_eq!(turns(&runs, 5 * HOUR, &red), 0);
        assert_eq!(turns(&runs, HOUR, &red), 1);
        assert_eq!(turns(&runs, HOUR, &green), 0);
        assert_eq!(turns(&runs, HOUR, &red), 0);
        // Six hours after the agent was last told, and not after it came back.
        assert_eq!(turns(&runs, 3 * HOUR, &red), 0);
        assert_eq!(turns(&runs, HOUR, &red), 1);
        assert!(runs.sent.borrow()[1].contains("still red, "));
        assert!(runs.sent.borrow()[2].contains("- slugger mail: red 2 times since "));
    }

    #[test]
    fn a_line_that_never_stops_coming_and_going_is_said_again_every_six_hours() {
        for (actor, expected) in [
            ("agent-runnable", vec![0, 6 * HOUR, 12 * HOUR]),
            ("human-required", vec![0]),
        ] {
            let runs = runs();
            let (mut red, green) = (mail(Some("off")), mail(None));
            red[0].1[1].actor = Some(actor.into());
            let told: Vec<u64> = (0..=26)
                .filter(|step| {
                    let found = if step % 2 == 0 { &red } else { &green };
                    turns(&runs, if *step == 0 { 0 } else { 30 * MINUTE }, found) == 1
                })
                .map(|step| step * 30 * MINUTE)
                .collect();
            assert_eq!(told, expected, "{actor}: {:?}", runs.sent.borrow());
            for (text, times) in runs.sent.borrow().iter().skip(1).zip([7, 13]) {
                let says = format!("- slugger mail: red {times} times since ");
                assert!(text.contains(&says), "{text}");
            }
        }
    }

    #[test]
    fn a_reminder_that_fails_as_a_line_comes_back_is_sent_by_the_next_run() {
        let runs = runs();
        let (red, green) = (mail(Some("off")), mail(None));
        assert_eq!(turns(&runs, 0, &red), 1);
        assert_eq!(turns(&runs, 5 * HOUR, &green), 0);
        age(&runs, HOUR);
        let did = tell(
            "slugger",
            &[member("slugger")],
            &mut red.clone(),
            runs.home.path(),
            Run {
                read_ms: now_ms(),
                ..Run::default()
            },
            &|_| red.clone(),
            &|_, _| Err("it waits for a credential".into()),
        );
        assert_eq!((&did["new_red"], &did["sent"]), (&json!(1), &json!(false)));
        assert_eq!(turns(&runs, 30 * MINUTE, &red), 1);
        assert!(runs.sent.borrow()[1].contains("- slugger mail: red 2 times since "));
        assert_eq!(turns(&runs, 30 * MINUTE, &red), 0);
    }

    #[test]
    fn a_line_a_probe_saw_come_back_is_cleared_by_a_probe() {
        let runs = runs();
        let (red, green) = (mail(Some("off")), mail(None));
        assert_eq!(turns(&runs, 0, &red), 1);
        assert_eq!(turns(&runs, HOUR, &green), 0);
        runs.probe.set(true);
        assert_eq!(turns(&runs, HOUR, &red), 0);
        runs.probe.set(false);
        assert_eq!(turns(&runs, HOUR, &green), 0);
        assert_eq!(turns(&runs, 4 * HOUR, &green), 0);
        runs.probe.set(true);
        assert_eq!(turns(&runs, 0, &green), 0);
        assert_eq!(turns(&runs, 4 * HOUR, &green), 1);
        assert!(runs.sent.borrow()[1].contains("green now"));
    }

    #[test]
    fn another_problem_that_only_waits_to_be_called_over_leaves_its_area_green() {
        let runs = runs();
        let read = |problems: &[&str]| {
            let mut lines = vec![line("lanes", true, "ok")];
            lines.extend(problems.iter().map(|says| line("mcp", false, says)));
            if problems.is_empty() {
                lines.push(line("mcp", true, "both run"));
            }
            vec![(member("slugger"), lines)]
        };
        assert_eq!(turns(&runs, 0, &read(&["`x` is down", "`y` is down"])), 1);
        assert_eq!(turns(&runs, HOUR, &read(&["`y` is down"])), 0);
        assert_eq!(turns(&runs, 2 * HOUR, &read(&[])), 0);
        // The first has stayed green for three hours, and the second for one.
        assert_eq!(turns(&runs, HOUR, &read(&[])), 1);
        let sent = runs.sent.borrow();
        assert!(
            sent[1].contains("- slugger mcp: green now. "),
            "{}",
            sent[1]
        );
    }

    /// The version before this one kept neither when a line was green nor how often it was red.
    #[test]
    fn what_an_older_version_told_is_neither_told_again_nor_lost() {
        let (red, green) = (mail(Some("off")), mail(None));
        for (found, later) in [(&red, 0), (&green, 1)] {
            let runs = runs();
            let path = said(runs.home.path());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let at = now_ms() - HOUR;
            let kept = json!({"slugger mail: off": {"says": "slugger mail: off", "at_ms": at,
                "since_ms": at, "probe": false}});
            std::fs::write(&path, kept.to_string()).unwrap();
            assert_eq!(turns(&runs, 0, found), 0);
            let now: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(now["slugger mail: off"]["since_ms"], at);
            assert_eq!(turns(&runs, 3 * HOUR, found), later);
        }
    }

    /// The agent itself, and a peer that `--all` reads over ssh.
    fn own_and_peer() -> [Member; 2] {
        let mut peer = member("far");
        peer.ssh = Some("box".into());
        [member("slugger"), peer]
    }

    /// A report of `m`, whose daemon has been up for `up` minutes.
    fn up(m: &Member, up: u64, mut lines: Vec<Line>) -> Read {
        lines.insert(0, line("lanes", true, "ok"));
        lines[0].up = Some(peers::Uptime {
            up_ms: Some(up * MINUTE),
            settled_run: None,
        });
        vec![(m.clone(), lines)]
    }

    /// `found`, whose daemon says that the run which started at `run` last stayed up for long.
    fn after_run(mut found: Read, run: u64) -> Read {
        found[0].1[0].up.as_mut().unwrap().settled_run = Some(run);
        found
    }

    fn connecting() -> Line {
        let mut line = line("teams", false, "sense-teams isn't connected");
        line.settles = true;
        line
    }

    fn refused() -> Line {
        line("mail", false, "the sign-in was refused")
    }

    /// The times in `state/events/<name>.json`, each `by` minutes earlier from now on.
    fn age_events(runs: &Runs, name: &str, by: u64) {
        let root = member("slugger").local_root(Some(runs.home.path()));
        let path = root.join("state/events").join(format!("{name}.json"));
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let mut kept: BTreeMap<String, Value> = serde_json::from_slice(&bytes).unwrap();
        for value in kept.values_mut() {
            let earlier = |at: &Value| json!(at.as_u64().unwrap() - by * MINUTE);
            match value.as_object_mut() {
                Some(wait) => {
                    let times = wait.iter_mut().filter(|(name, _)| name.ends_with("_ms"));
                    times.for_each(|(_, at)| *at = earlier(at));
                }
                None => *value = earlier(value),
            }
        }
        std::fs::write(&path, serde_json::to_string(&kept).unwrap()).unwrap();
    }

    /// Runs over `found`, `minutes` after the run before, and answers what that sent.
    fn sent(runs: &Runs, minutes: u64, found: &Read) -> Vec<String> {
        age_events(runs, "doctor-settling", minutes);
        let before = runs.sent.borrow().len();
        turns(runs, minutes * MINUTE, found);
        runs.sent.borrow()[before..].to_vec()
    }

    #[test]
    fn a_line_that_clears_once_its_daemon_has_settled_starts_no_turn() {
        for m in own_and_peer() {
            let runs = runs();
            assert_eq!(sent(&runs, 0, &up(&m, 1, vec![connecting()])), [""; 0]);
            assert_eq!(sent(&runs, 15, &up(&m, 16, vec![])), [""; 0]);
            assert_eq!(sent(&runs, 300, &up(&m, 316, vec![])), [""; 0]);
        }
    }

    #[test]
    fn a_line_still_red_once_its_daemon_has_settled_is_told_by_the_next_run() {
        for m in own_and_peer() {
            let runs = runs();
            let found = up(&m, 9, vec![connecting()]);
            let did = runs.run(None, &found, &found);
            assert_eq!(did["settling"], json!([format!("{} teams", m.agent)]));
            assert_eq!((&did["sent"], &did["new_red"]), (&json!(false), &json!(0)));
            let told = sent(&runs, 1, &up(&m, 10, vec![connecting()]));
            assert_eq!(told.len(), 1, "{}", m.agent);
            assert!(told[0].contains("teams: sense-teams isn't connected"));
            assert!(!told[0].contains("only just started"), "{}", told[0]);
        }
    }

    /// Whichever run leaves a line of its own alone, the daemon's own comes ten looks later.
    #[test]
    fn the_daemon_reads_its_own_doctor_again_soon_after_a_line_was_left_alone() {
        let looks = |lines: Vec<Line>, probe: bool| {
            let runs = runs();
            let m = member("slugger");
            let root = m.local_root(Some(runs.home.path()));
            let mut found = up(&m, 1, lines);
            found[0].1[0].probed = true;
            runs.probe.set(true);
            sent(&runs, 0, &up(&m, 600, vec![]));
            std::fs::write(peers::doctor_probed(&root), "").unwrap();
            runs.probe.set(probe);
            sent(&runs, 0, &found);
            let mut watch = peers::OwnDoctorWatch::default();
            let now = SystemTime::now();
            (1..=60).find(|n| watch.check(&root, now + Duration::from_secs(60 * n)))
        };
        for probe in [false, true] {
            assert_eq!(looks(vec![connecting()], probe), Some(10));
            assert!(looks(vec![], probe) > Some(30));
        }
    }

    /// The scheduled `--all` comes every 15 minutes and keeps the peer watch away. Should it stop
    /// coming, the watch soon reads the peer itself.
    #[test]
    fn a_peer_with_a_line_left_alone_is_kept_from_the_watch_for_20_minutes() {
        let [_, peer] = own_and_peer();
        let kept_for = |lines: Vec<Line>| {
            let runs = runs();
            let before = now_ms();
            sent(&runs, 0, &up(&peer, 1, lines));
            let root = member("slugger").local_root(Some(runs.home.path()));
            let told = std::fs::read(root.join("state/events/doctor-told.json")).unwrap();
            let told: Value = serde_json::from_slice(&told).unwrap();
            let until = told["far"].as_u64().unwrap() + peers::READ_EVERY.as_millis() as u64;
            let left = until - before;
            left / MINUTE
        };
        assert_eq!(kept_for(vec![connecting()]), 20);
        assert_eq!(kept_for(vec![refused()]), 30);
    }

    #[test]
    fn a_fault_the_start_does_not_explain_is_told_at_once_and_says_what_was_left_out() {
        for m in own_and_peer() {
            let runs = runs();
            let whose = if m.ssh.is_none() { "Your" } else { "far's" };
            let mut unanswered = connecting();
            unanswered.area = "telegram".into();
            unanswered.says = "a message has no reply".into();
            let mut failed = connecting();
            failed.area = "imessage".into();
            failed.about_messages = true;
            let found = vec![connecting(), refused(), unanswered, failed];
            let told = sent(&runs, 0, &up(&m, 1, found));
            assert_eq!(told.len(), 1);
            assert!(told[0].contains("3 red line(s)"), "{}", told[0]);
            for area in ["mail", "telegram", "imessage"] {
                let red = format!("- {} {area}: ", m.agent);
                assert!(told[0].contains(&red), "{}", told[0]);
            }
            assert!(!told[0].contains("- teams"), "{}", told[0]);
            let note = format!(
                "{whose} daemon had only just started, so red lines that the start explains \
                 aren't in this list: teams."
            );
            assert!(told[0].contains(&note), "{}", told[0]);
        }
    }

    #[test]
    fn a_daemon_that_keeps_restarting_gets_the_wait_once() {
        for m in own_and_peer() {
            let runs = runs();
            let young = up(&m, 2, vec![connecting()]);
            assert_eq!(sent(&runs, 0, &young), [""; 0]);
            assert_eq!(sent(&runs, 5, &young), [""; 0]);
            // Nothing is red at one of the looks, and the wait still counts from the first.
            assert_eq!(sent(&runs, 2, &up(&m, 1, vec![])), [""; 0]);
            assert_eq!(sent(&runs, 4, &young).len(), 1, "{}", m.agent);

            // Once it has stayed up, another restart gets a wait of its own.
            assert_eq!(sent(&runs, 15, &up(&m, 17, vec![])), [""; 0]);
            let mut other = connecting();
            other.area = "voice".into();
            assert_eq!(sent(&runs, 15, &up(&m, 1, vec![other])), [""; 0]);
        }
    }

    /// It ran for 20 minutes between two looks, then for two, and had just started at the second.
    #[test]
    fn a_daemon_that_stayed_up_between_two_looks_gets_a_new_wait() {
        for m in own_and_peer() {
            let red = |run| after_run(up(&m, 2, vec![connecting()]), run);
            let green = |minutes, run| after_run(up(&m, minutes, vec![]), run);
            for (clears, turns) in [(true, 0), (false, 1)] {
                let runs = runs();
                assert_eq!(sent(&runs, 0, &red(5)), [""; 0]);
                assert_eq!(sent(&runs, 15, &green(6, 5)), [""; 0]);
                assert_eq!(sent(&runs, 17, &red(7)), [""; 0]);
                let mut end = after_run(up(&m, 12, vec![connecting()]), 8);
                if clears {
                    end = green(12, 8);
                }
                assert_eq!(sent(&runs, 10, &end).len(), turns, "{}", m.agent);
            }
        }
    }

    /// A long run came before the first of the restarts.
    #[test]
    fn what_a_restarting_daemon_says_of_an_earlier_run_gives_no_second_wait() {
        for m in own_and_peer() {
            let red = |run| after_run(up(&m, 2, vec![connecting()]), run);
            let mut down = up(&m, 0, vec![]);
            down[0].1[0].up = Some(peers::Uptime::default());
            let older = up(&m, 2, vec![connecting()]);
            // The same run, a record lost since, a clock set back, and a build that began to say.
            for (first, then) in [
                (red(5), red(5)),
                (red(5), red(0)),
                (red(5), red(4)),
                (red(5), older.clone()),
                (older, red(5)),
            ] {
                let runs = runs();
                assert_eq!(sent(&runs, 0, &first), [""; 0]);
                assert_eq!(sent(&runs, 6, &down), [""; 0]);
                assert_eq!(sent(&runs, 6, &then).len(), 1, "{}", m.agent);
            }
        }
    }

    #[test]
    fn a_daemon_found_down_between_two_starts_gets_no_second_wait() {
        for m in own_and_peer() {
            let young = up(&m, 2, vec![connecting()]);
            let mut down = up(&m, 0, vec![]);
            down[0].1[0].up = Some(peers::Uptime::default());

            let looping = runs();
            assert_eq!(sent(&looping, 0, &young), [""; 0]);
            assert_eq!(sent(&looping, 15, &down), [""; 0]);
            assert_eq!(sent(&looping, 15, &young).len(), 1, "{}", m.agent);

            // After more than an hour down, a start is another matter.
            let stopped = runs();
            assert_eq!(sent(&stopped, 0, &young), [""; 0]);
            for _ in 0..5 {
                assert_eq!(sent(&stopped, 15, &down), [""; 0]);
            }
            assert_eq!(sent(&stopped, 15, &young), [""; 0]);
        }
    }

    /// Nothing looked between the end of its three green hours and the restart.
    #[test]
    fn a_line_back_after_three_green_hours_is_told_though_it_was_left_alone_first() {
        for m in own_and_peer() {
            let runs = runs();
            let red = |minutes| up(&m, minutes, vec![connecting()]);
            assert_eq!(sent(&runs, 0, &red(600)).len(), 1);
            assert_eq!(sent(&runs, 15, &up(&m, 615, vec![])), [""; 0]);
            assert_eq!(sent(&runs, 185, &red(3)), [""; 0]);
            assert_eq!(sent(&runs, 15, &red(18)).len(), 1, "{}", m.agent);
        }
    }

    #[test]
    fn a_line_told_before_the_restart_is_neither_told_again_nor_called_cleared() {
        for m in own_and_peer() {
            let runs = runs();
            let day = 24 * 60;
            assert_eq!(sent(&runs, 0, &up(&m, day, vec![connecting()])).len(), 1);
            assert_eq!(sent(&runs, 15, &up(&m, 1, vec![connecting()])), [""; 0]);
            let kept: Value =
                serde_json::from_slice(&std::fs::read(said(runs.home.path())).unwrap()).unwrap();
            let kept = kept.as_object().unwrap().values().next().unwrap();
            assert!(kept["green_ms"].is_null(), "{kept}");
            assert_eq!(sent(&runs, 15, &up(&m, 16, vec![connecting()])), [""; 0]);

            // Time left alone isn't time green, so what was green before doesn't add up.
            assert_eq!(sent(&runs, 15, &up(&m, 31, vec![])), [""; 0]);
            assert_eq!(sent(&runs, 170, &up(&m, 1, vec![connecting()])), [""; 0]);
            assert_eq!(sent(&runs, 15, &up(&m, 16, vec![connecting()])), [""; 0]);
            assert_eq!(sent(&runs, 15, &up(&m, 31, vec![])), [""; 0]);
            let cleared = sent(&runs, 180, &up(&m, 211, vec![]));
            assert_eq!(cleared.len(), 1);
            assert!(
                cleared[0].contains("teams: no longer listed"),
                "{}",
                cleared[0]
            );
        }
    }

    /// Another problem told of the same area isn't called green while this one is left alone.
    #[test]
    fn an_area_with_a_line_left_alone_is_not_called_green() {
        for m in own_and_peer() {
            let runs = runs();
            let mut other = connecting();
            (other.says, other.settles) = ("its token was refused".into(), false);
            assert_eq!(sent(&runs, 0, &up(&m, 600, vec![other])).len(), 1);
            assert_eq!(sent(&runs, 15, &up(&m, 1, vec![connecting()])), [""; 0]);
            let young = up(&m, 2, vec![connecting()]);
            let told = sent(&runs, 300, &young);
            assert_eq!(told.len(), 1);
            assert!(told[0].contains("not proven green"), "{}", told[0]);
        }
    }

    /// The daemon's ten minutes can end, or it can restart, between the two looks.
    #[test]
    fn the_second_look_judges_the_wait_anew() {
        for m in own_and_peer() {
            let both = vec![connecting(), refused()];
            let (young, old) = (up(&m, 9, both.clone()), up(&m, 10, both));
            for (first, then, lines) in [(&young, &old, 2), (&old, &young, 1)] {
                let runs = runs();
                runs.run(None, first, then);
                let told = runs.sent.borrow()[0].clone();
                assert!(told.contains(&format!("{lines} red line(s)")), "{told}");
            }
        }
    }

    #[test]
    fn a_wait_that_cannot_be_saved_is_not_given() {
        for m in own_and_peer() {
            let runs = runs();
            let root = member("slugger").local_root(Some(runs.home.path()));
            std::fs::create_dir_all(root.join("state/events/doctor-settling.json")).unwrap();
            let young = up(&m, 1, vec![connecting()]);
            assert_eq!(sent(&runs, 0, &young).len(), 1, "{}", m.agent);
        }
    }

    #[test]
    fn a_daemon_that_does_not_say_how_long_it_is_up_gets_no_wait() {
        for m in own_and_peer() {
            let runs = runs();
            let mut found = up(&m, 1, vec![connecting()]);
            found[0].1[0].up = Some(peers::Uptime::default());
            assert_eq!(sent(&runs, 0, &found).len(), 1);
        }
    }

    /// After a reboot the services still starting are named as before.
    #[test]
    fn after_a_reboot_only_what_the_daemons_start_explains_is_left_out() {
        let m = member("slugger");
        let runs = runs();
        sent(&runs, 0, &up(&m, 600, vec![]));
        let young = up(&m, 1, vec![connecting(), refused()]);
        let did = runs.run(Some(now_ms() + MINUTE), &young, &young);
        assert_eq!(did["starting"], 1, "{did}");
        let told = runs.sent.borrow()[0].clone();
        assert!(
            told.contains("maybe still starting: slugger mail."),
            "{told}"
        );
        assert!(told.contains("aren't in this list: teams."), "{told}");
    }
}
