//! `ouro-v2 doctor --tell <agent>`: tells one agent what is red. Each red line is sent when it
//! first turns red. Reminders after [`peers::SAY_AGAIN`] skip lines needing a person or owned by
//! open work. A habit that can't run and a keychain replaced at a past restart are said once. A
//! sign-in that ends soon is said once for each date, to one of the agent's copies
//! ([`copies::end_left_to_another`]), so its person is asked once. When a line clears the agent
//! hears it.
//!
//! Each agent's daemon runs this for its own doctor ([`peers::watch_own`]). With `--all`, run on a
//! schedule, it tells the agent about the whole fleet. Both keep what was told in one file, the
//! agent's own [`peers::doctor_said`], so neither repeats the other. A line is written there just
//! before it is sent and taken out if the send fails, so the next run tries again. Each red line is
//! read again just before it is sent. What a `--probe` run told, only a `--probe` run can clear,
//! since the others don't look at all it did. Nor does a green read before the telling. A `--probe`
//! run that told what it had also marks [`peers::doctor_probed`], which the daemon's own run goes by.
//!
//! The first run after this Mac restarted finds services that haven't started yet. It names them
//! in one line, and the next run sends the ones still red. A restart is one since that file was
//! last written, which every run that told what it had does.

use crate::doctor_fleet::{INFRA, Member, Owner, REPAIRED};
use crate::doctor_report::{HABITS, LOGIN_AT_BOOT, Line, PEER_DARK};
use crate::{ControlClient, Reached};
use ouro_core::{OsRng, random_hex};
use ouro_daemon::heart::copies;
use ouro_daemon::nerves::plugin_health;
use ouro_daemon::senses::peers;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

// Only for matching notices persisted by earlier doctors.
const OLD_LOGIN: &str = "custody: macOS auto-login is configured, but this session does not prove that its password unlocks the login keychain";

/// Where versions before 2026-12-24 kept what was told, without times. Read until the agent's own
/// file exists.
fn told_before(home: &Path) -> PathBuf {
    home.join(".ouro-cli").join("doctor-told.json")
}

/// Each red line told in the file at `path`, by its [`key`], until it clears.
fn kept(path: &Path) -> BTreeMap<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// The red [`INFRA`] lines the agent in `root` was told of and that haven't cleared: which problem
/// each is, and what it said, both from the service's name on.
pub(crate) fn infra_told(root: &Path) -> BTreeMap<String, String> {
    let bare = |s: &str| Some(s.strip_prefix(INFRA)?.trim_start().to_string());
    kept(&peers::doctor_said(root))
        .iter()
        .filter_map(|(k, v)| Some((bare(k)?, bare(v["says"].as_str()?)?)))
        .collect()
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

/// Whether `area` is the one line of an agent whose doctor gave no report. An infra service may be
/// called that too.
fn no_report(m: &Member, area: &str) -> bool {
    m.agent != INFRA && area == "doctor"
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
/// agent's doctor gave no report, or that area says part of it went unread. Nor has an infra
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
        let reported = m.agent == INFRA || lines.iter().any(|l| l.area == "lanes");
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
                    Some(p) if l.ok => line == peers::problem(&l.area, Some(p), ""),
                    _ => line.starts_with(&peers::unread_prefix(&l.area, l.problem.as_deref())),
                })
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
        || line.problem.as_deref().is_some_and(at_login);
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
            !red.iter()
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

/// The message the agent gets: each newly red line with its fix, what cleared, then what doctor
/// `repaired`, since a repair can change the agent's own files.
pub(crate) fn message(
    fresh: &[(String, &Member, &Line)],
    cleared: &[String],
    repaired: &[String],
    told: &BTreeMap<String, String>,
    restart: Option<(u64, Vec<String>)>,
    whole: &str,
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
             person or have an open owner. You'll hear when a line clears.",
            fresh.len(),
            peers::SAY_AGAIN.as_secs() / 3600
        ));
        for (k, m, l) in fresh {
            let still = if told.contains_key(k) {
                "still red, "
            } else {
                ""
            };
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
        out.push("Doctor: cleared, now green:".into());
        for k in cleared {
            let was = told.get(k).map_or(k.as_str(), String::as_str);
            out.push(format!("- {was}"));
        }
    }
    if !repaired.is_empty() {
        out.push("Doctor repaired this by itself:".into());
        out.extend(repaired.iter().map(|r| format!("- {r}")));
    }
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
    let from = match recorded_at {
        Some(_) => path.clone(),
        None => told_before(home),
    };
    let last_run = modified(&from);
    let kept = kept(&from);
    let now = now_ms();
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
    // Only the first look repairs. An agent elsewhere hears of its own.
    let repaired: Vec<String> = results
        .iter()
        .filter(|(m, _)| m.agent == target)
        .flat_map(|(_, lines)| lines.iter().filter(|l| l.area == REPAIRED))
        .map(|l| l.says.clone())
        .collect();
    // The agent's daemon woke it for a dark peer itself, so that line is only said again later.
    for (k, _, l) in news(results, &told).0 {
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
    for (k, m, l) in news(results, &BTreeMap::new()).0 {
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
            probed.remove(&k);
            told.remove(&k);
            ends.remove(&k);
            continue;
        };
        if !held {
            at.insert(k.clone(), now);
        }
        probed.insert(k.clone(), run.probe || probed.get(&k) == Some(&true));
        told.insert(k.clone(), format!("{} {}: {}", m.agent, l.area, l.says));
        ends.insert(k, (date, Some(quiet.into())));
    }
    let was_red: Vec<(Member, String)> = to_say(results, &at, now)
        .into_iter()
        .map(|(_, m, l)| (m.clone(), confirmation(l).to_owned()))
        .collect();
    let mut doubted: Vec<Member> = was_red.iter().map(|(m, _)| m.clone()).collect();
    doubted.dedup();
    if !doubted.is_empty() {
        // A second look that got no report says nothing about what the first one read.
        // Nor does a service it couldn't check.
        let reported =
            |(m, lines): &(Member, Vec<Line>)| !lines.iter().any(|l| no_report(m, &l.area));
        for (m, mut lines) in again(&doubted).into_iter().filter(reported) {
            if let Some(read) = results.iter_mut().find(|(r, _)| *r == m) {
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
    let results = &*results;
    let mut fresh = to_say(results, &at, now);
    let mut cleared = news(results, &told).1;
    // Another run may have told of a failure since this one read that line as green.
    cleared.retain(|k| (run.probe || !probed[k]) && at[k] <= run.read_ms);
    // What this copy wasn't told it doesn't hear cleared.
    let quiet = |k: &String| ends.get(k).is_some_and(|(_, quiet)| quiet.is_some());
    for k in cleared.extract_if(.., |k| quiet(k)) {
        told.remove(&k);
    }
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
    let turn = format!("doctor:{now}-{}", random_hex(&OsRng, 6));
    let record = |told: &BTreeMap<String, String>,
                  at: &BTreeMap<String, u64>,
                  probed: &BTreeMap<String, bool>,
                  ends: &BTreeMap<String, (u64, Option<String>)>| {
        let kept: BTreeMap<&String, Value> = told
            .iter()
            .map(|(k, says)| {
                let mut entry = json!({"says": says, "at_ms": at.get(k), "probe": probed.get(k)});
                if let Some((date, quiet)) = ends.get(k) {
                    entry["ends_ms"] = json!(date);
                    entry["quiet"] = json!(quiet);
                }
                if let Some((_, m, l)) = fresh.iter().find(|(key, _, _)| key == k) {
                    if peer(m, l) {
                        entry["peer_turn"] = json!(turn);
                    }
                } else if let Some(Some(previous)) = turns.get(k) {
                    entry["peer_turn"] = previous.clone();
                }
                (k, entry)
            })
            .collect();
        std::fs::create_dir_all(path.parent().unwrap_or(&own))
            .and_then(|()| {
                std::fs::write(&path, serde_json::to_vec_pretty(&kept).unwrap_or_default())
            })
            .is_ok()
    };
    // Its own watch on these agents needn't read them again, once this run has told what it read.
    let mut record_peers = || {
        let read = results
            .iter()
            .filter(|(m, lines)| m.ssh.is_some() && lines.iter().any(|l| l.area == "lanes"));
        let mut agents = Vec::new();
        for (m, lines) in read {
            agents.push(m.agent.as_str());
            if m.agent != target {
                let login = login_clearance(&m.agent);
                let red = lines
                    .iter()
                    .filter(|l| !l.ok || l.unread && l.problem.is_some())
                    .filter(|l| !l.problem.as_deref().is_some_and(at_login))
                    .map(|l| key(&m.agent, l))
                    .chain(unread(&login, results).then_some(login));
                let missing = lines
                    .iter()
                    .filter(|l| l.unread && (!l.ok || l.problem.is_none()))
                    .map(|l| peers::unread_scope(&l.area, l.problem.as_deref(), l.ok));
                reads.observe(&m.agent, run.read_ms, red, missing, |k| unread(k, results));
            }
        }
        agents.is_empty()
            || (reads.save(&own).is_ok() && peers::told(&own, &agents, now_ms()).is_ok())
    };
    let record_probe = || {
        !run.probe
            || !results
                .iter()
                .any(|(m, lines)| m == own_member && lines.iter().any(|l| l.probed))
            || std::fs::write(peers::doctor_probed(&own), now_ms().to_string()).is_ok()
    };
    let mut finish = |recorded: bool| {
        let peers_recorded = record_peers();
        recorded && record_probe() && peers_recorded && local_read
    };
    // Another run told the agent while this one read: the next one looks at what is left.
    if modified(&path) != recorded_at {
        return json!({"agent": target, "sent": false, "new_red": fresh.len(),
            "cleared": cleared.len(), "told_meanwhile": true});
    }
    if fresh.is_empty() && cleared.is_empty() && starting.is_empty() && repaired.is_empty() {
        let recorded = finish(record(&told, &at, &probed, &ends));
        return json!({"agent": target, "sent": false, "new_red": 0, "cleared": 0,
            "recorded": recorded});
    }
    let waiting = starting.len();
    let restart = restarted.filter(|_| waiting > 0).map(|at| (at, starting));
    let whole = match results.as_slice() {
        [(m, _)] => format!("`ouro-v2 doctor --agent {}`", m.agent),
        _ => "`ouro-v2 doctor --all`".into(),
    };
    let text = message(&fresh, &cleared, &repaired, &told, restart, &whole);
    let before = std::fs::read(&path).ok();
    let mut next = told;
    for k in &cleared {
        next.remove(k);
    }
    // Later than the second look, so a run that read a green before it clears nothing.
    let now = now_ms();
    for (k, m, l) in &fresh {
        if let Some(check) = supersedes(k, l) {
            next.remove(check);
        }
        at.insert(k.clone(), now);
        probed.insert(k.clone(), run.probe || probed.get(k) == Some(&true));
        next.insert(k.clone(), format!("{} {}: {}", m.agent, l.area, l.says));
        if let Some(date) = l.ends_ms {
            ends.insert(k.clone(), (date, None));
        }
    }
    // Written before the agent's turn, which can take minutes, so a run that starts meanwhile
    // doesn't say it too.
    let recorded = record(&next, &at, &probed, &ends);
    if let Err(error) = send(&text, &turn) {
        // As it was, and as old: when it was written says when the agent last heard.
        let _ = match (before, recorded_at) {
            (Some(before), Some(at)) => std::fs::write(&path, before)
                .and_then(|()| std::fs::File::options().write(true).open(&path))
                .and_then(|file| file.set_modified(at)),
            _ => std::fs::remove_file(&path),
        };
        return json!({"agent": target, "sent": false, "error": error,
            "new_red": fresh.len(), "cleared": cleared.len(), "starting": waiting});
    }
    let recorded = finish(recorded);
    json!({"agent": target, "sent": true, "new_red": fresh.len(), "cleared": cleared.len(),
        "starting": waiting, "recorded": recorded})
}

pub(crate) fn ms(at: SystemTime) -> u64 {
    at.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn now_ms() -> u64 {
    ms(SystemTime::now())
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
        .map(drop)
        .or_else(|error| arrived(&root, key).then_some(()).ok_or(error))
}

/// Whether the agent holds the message sent as `key` though no reply came back: a daemon that
/// stops while it answers runs the turn again when it starts.
fn arrived(root: &Path, key: &str) -> bool {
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
            message(&fresh, &cleared, &[], &told, None, "`ouro-v2 doctor --all`"),
            "Doctor: 1 red line(s) for you. Reminders after 6 hours skip fixes that need a person or have an open owner. You'll hear when a line clears.\n\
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

        // Green again: it cleared, and says what it was.
        let green = run("connected", false);
        let (fresh, cleared) = news(&green, &told);
        assert!(fresh.is_empty());
        assert_eq!(
            message(&fresh, &cleared, &[], &told, None, "`ouro-v2 doctor --all`"),
            "Doctor: cleared, now green:\n\
             - slugger imessage: latest message 12 min ago, no reply\n\
             The whole picture: `ouro-v2 doctor --all`."
        );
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
            let send = |text: &str, _: &str| {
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
            told["at_ms"] = json!(told["at_ms"].as_u64().unwrap() - by);
        }
        std::fs::write(&path, kept.to_string()).unwrap();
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
        assert_eq!(runs.run(None, &green, &green)["cleared"], 1);
        runs.probe.set(true);
        assert_eq!(runs.run(None, &green, &green)["cleared"], 1);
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
        assert_eq!(run(&read(&["fake-2"]))["cleared"], 1);
        assert_eq!(run(&read(&[]))["cleared"], 1);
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
        assert_eq!(runs.run(None, &none, &none)["cleared"], 1);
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
        let one = run("plugin `one`: invalid skill /a");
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
            assert_eq!(peers::turned_red(&mut peer, &json, 1).len(), notices);
            let found = vec![(m, lines)];
            let did = runs.run(None, &found, &found);
            assert_eq!(did["new_red"], notices, "{did}");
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
        assert!(
            last.contains("fake-2")
                && last.contains("cleared, now green:\n- slugger bundle: plugin `fake-1`")
        );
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
        assert_eq!(runs.run(None, &green, &green)["cleared"], 3);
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
        assert_eq!(runs.run(None, &green, &green)["cleared"], 3);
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
        assert_eq!(runs.run(None, &green, &green)["cleared"], 3);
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
        let both = [found("mail"), found("voice")].concat();
        let did = tell(
            "slugger",
            &[member("slugger")],
            &mut both.clone(),
            runs.home.path(),
            Run::default(),
            &|_| both.clone(),
            &|_, _| {
                // A run that starts during the turn finds it told.
                assert!(state().0.contains("voice"));
                Err("the turn failed".into())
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
        }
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
        assert_eq!(runs.run(None, &green, &green)["cleared"], 1);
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
        // Red for another reason, it is told, and "cleared, now green" isn't said of the first.
        let mut unreadable = mail_mx(Some(false), "couldn't check: Not Found (HTTP 404)");
        unreadable[0].1[1].unread = true;
        let did = runs.run(None, &unreadable, &unreadable);
        assert_eq!(
            (&did["new_red"], &did["cleared"]),
            (&json!(1), &json!(0)),
            "{did}"
        );
        let passed = mail_mx(Some(true), "succeeded");
        assert_eq!(runs.run(None, &passed, &passed)["cleared"], 2);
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
        assert_eq!(runs.run(None, &passed, &passed)["cleared"], 1);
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
}
