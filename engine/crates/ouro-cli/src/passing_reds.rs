//! Which of doctor's red lines say nothing against the build that was just installed.
//!
//! An update is a restart, and a restart cuts off the push that was running and the notes the
//! agent's copies write each other. On a busy Mac both take long to come back, and putting the
//! release back is one more restart. So [`crate::auto_update`] asks here about these lines before
//! it does. Each answer comes from the facts in doctor's `data`. Where one is missing, the red
//! counts against the build.

use crate::auto_update::Doctor;
use crate::doctor_report::{ANSWERING, HABITS, Line};
use ouro_daemon::heart::apps::APP_NOT_YET;
use ouro_daemon::heart::copies::{
    COPIES_TOO_FEW, COPY_NOT_HEARD, NOTES_OUT_OF_REACH, NOTES_UNREAD, Readiness, readiness,
};
use ouro_daemon::nerves::sense_checks::codes::{DAEMON_NOT_ANSWERING, SENSE_DISCONNECTED};
use ouro_daemon::nerves::sense_checks::reaches_people;
use serde_json::Value;

/// What a red line says about the build.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    /// Never anything: why.
    Never(&'static str),
    /// Nothing so far: why. A later look may find a cause that does count.
    NotYet(&'static str),
    /// It counts against the build, as any other line does.
    Counts,
}

/// Why `area` is red in `seen`.
pub(crate) fn cause(area: &str, seen: &Doctor) -> Cause {
    // Also when it is gone: this build may not read the count that the one before it kept.
    if area == "opening" {
        return Cause::Never("it is about the chat it was counted in, whatever the build");
    }
    if !seen.lines.iter().any(|(a, ok)| a == area && !ok) {
        return Cause::Counts;
    }
    let data = &seen.data;
    let passes = match area {
        "sync" => sync(data),
        "copies" => copies(data),
        "teams bot" if seen.lines.iter().all(|(a, ok)| a != "teams" || *ok) => teams_bot(data),
        _ => None,
    };
    passes.map_or(Cause::Counts, Cause::NotYet)
}

/// Whether the red `line` of the report `data` can be red only because the daemon has just started,
/// so that it clears once the daemon has been up for a while. [`cause`] asks more: that the facts
/// show the new build at work. Here the reader gives the line a few minutes and then counts it, so
/// it is enough that a start alone explains it. A line not named here counts at once.
pub(crate) fn settles(line: &Line, data: &Value) -> bool {
    let problem = line.problem.as_deref();
    let agents = line.actor.as_deref() == Some("agent-runnable");
    match line.area.as_str() {
        // Without a time no try is recorded, or only an old one.
        "sync" => {
            let why = data["sync"]["problem"].as_str().unwrap_or_default();
            sync(data).is_some() && (data["sync"]["at_ms"].is_null() || crate::sync::clears(why))
        }
        // `off` is a fault of this machine's setup.
        "copies" => {
            agents
                && data["copies"]["off"].is_null()
                && matches!(
                    problem,
                    Some(COPY_NOT_HEARD | COPIES_TOO_FEW | NOTES_UNREAD)
                )
        }
        "waiting" => problem == Some(NOTES_OUT_OF_REACH),
        "teams bot" => agents && bot_settles(&data["copies"]),
        ANSWERING => answering_settles(data),
        // Never one that can't run: its file is wrong.
        HABITS => problem.is_some_and(|p| p.ends_with(" late")),
        sense => data["senses"].as_array().is_some_and(|senses| {
            senses.iter().any(|s| {
                let code = s["code"].as_str();
                s["sense"] == sense
                    && s["says"] == line.says.as_str()
                    && matches!(code, Some(SENSE_DISCONNECTED | DAEMON_NOT_ANSWERING))
            })
        }),
    }
}

/// Whether all that is missing is missing for want of time. Here: the first note isn't out, or a
/// sense or app for people or the first look at the Teams bot has yet to come back. On another
/// machine: an app that hasn't said anything since the daemon there started.
fn answering_settles(data: &Value) -> bool {
    let Some(copies) = data["copies"].as_array() else {
        return false;
    };
    let Some(here) = copies.iter().find(|c| c["here"] == true) else {
        return false;
    };
    let app_to_come = |c: &Value| {
        let mut apps = c["apps"].as_object().into_iter().flatten();
        matches!(
            readiness(c),
            Readiness::NoSense
                | Readiness::Standby
                | Readiness::TeamsUnclear
                | Readiness::TeamsUnproved
        ) && apps.any(|(_, app)| app["why"] == APP_NOT_YET)
    };
    copies
        .iter()
        .any(|c| c["host"] != here["host"] && (readiness(c) == Readiness::Ready || app_to_come(c)))
        && match readiness(here) {
            // So another one isn't.
            Readiness::Ready => true,
            _ if app_to_come(here) => true,
            Readiness::Stale => here["clock_ahead"] != true,
            Readiness::NoSense => data["senses"].as_array().is_some_and(|senses| {
                // One that has yet to connect here has no code while another copy has it too, nor has
                // one that connected since the last note.
                senses.iter().any(|s| {
                    s["sense"].as_str().is_some_and(reaches_people)
                        && matches!(
                            s["code"].as_str(),
                            None | Some(SENSE_DISCONNECTED | DAEMON_NOT_ANSWERING)
                        )
                })
            }),
            Readiness::TeamsUnclear => here["teams"].is_null(),
            Readiness::TeamsUnproved => bot_settles(&data["copies"]),
            _ => false,
        }
}

/// Whether nothing the copies say of Teams needs more than time: each can read the others, no
/// model refuses a sign-in, and no setup is refused or waits for somebody.
fn bot_settles(copies: &Value) -> bool {
    copies.as_array().is_some_and(|copies| {
        copies.iter().all(|c| {
            let why = c["teams"]["why"].as_str();
            c["unreadable"] != true
                && c["teams"]["model_login_rejected"] != true
                && !matches!(
                    why,
                    Some("setup_refused" | "other_controller" | "other_bot")
                )
        })
    })
}

fn sync(data: &Value) -> Option<&'static str> {
    let started = data["started_ms"].as_u64()?;
    let sync = data["sync"].as_object()?;
    let tried = sync.get("at_ms").and_then(Value::as_u64);
    if tried.is_none_or(|at| at < started) {
        return Some("no push has ended since the restart");
    }
    (sync.get("push_failed")? == false)
        .then_some("no push failed other than by being cut off or running out of time")
}

/// How old the new build's last note may be. It writes one about every 30 seconds while another copy
/// is around, as one was when the line was green, so an older one is from a daemon that no longer
/// writes them.
// 5 minutes: worker for #6384 1-1, for a few rounds whose git steps each take their whole 20 s on
// a busy Mac, and still well within the 12 minutes of the check; guess, not measured.
const OWN_NOTE_MS: u64 = 5 * 60 * 1_000;

const OWN_LATE: &str = "this build writes and reads the copies' notes, but its own is not out yet";
const OTHER_LATE: &str =
    "this build writes and reads the copies' notes, but another copy's is late";

/// The agent's copies, and the note the new build wrote. Its daemon writes none before it has read
/// the others', so that note shows it does both.
fn notes(data: &Value) -> Option<(&Vec<Value>, &Value)> {
    let started = data["started_ms"].as_u64()?;
    let own = &data["own_note"];
    let copies = data["copies"].as_array()?;
    let readable = copies.iter().all(|c| c["unreadable"] != true);
    let fresh = own["at_ms"].as_u64()? >= started && own["age_ms"].as_u64()? <= OWN_NOTE_MS;
    (readable && fresh).then_some((copies, own))
}

fn copies(data: &Value) -> Option<&'static str> {
    let (copies, _) = notes(data)?;
    let (alive, late): (Vec<&Value>, Vec<&Value>) = copies.iter().partition(|c| c["alive"] == true);
    // A copy that can't tell its machine stays red however fast the notes are.
    if alive.iter().any(|c| !c["host"].is_string()) {
        return None;
    }
    if !alive.iter().any(|c| c["here"] == true) {
        return Some(OWN_LATE);
    }
    (!late.is_empty()).then_some(OTHER_LATE)
}

fn teams_bot(data: &Value) -> Option<&'static str> {
    let (copies, own) = notes(data)?;
    let word = &own["teams"];
    let verdict = &word["verdict"];
    let late = |c: &Value| c["alive"] != true;
    let bot_is_well = match verdict["kind"].as_str()? {
        "here" => true,
        // A holder proves its address in its notes, so one that is late can't.
        "held" => {
            let holder = copies
                .iter()
                .find(|c| c["machine"] == verdict["holder_machine"]);
            verdict["answers"] != false && (verdict["proves"] == true || holder.is_some_and(late))
        }
        _ => false,
    };
    let well = bot_is_well
        && word["offers"].is_string()
        && word["why"].is_null()
        && word["proved"] != false
        && word["unread"] != true
        && word["model_login_rejected"] != true;
    if !well {
        return None;
    }
    if own["sent"] != true {
        return Some(OWN_LATE);
    }
    let another = copies.iter().any(|c| late(c) && c["teams"].is_object());
    another.then_some(OTHER_LATE)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The areas of the lines of `data` that a start explains, and of its other red ones.
    fn split(data: Value) -> (Vec<String>, Vec<String>) {
        let lines = crate::doctor_report::lines(&data);
        for line in &lines {
            assert_eq!(line.to_json()["settles"] == true, line.settles);
            assert!(!line.settles || !line.ok, "{line:?}");
        }
        let red = lines.into_iter().filter(|l| !l.ok);
        let (settles, other): (Vec<_>, Vec<_>) = red.partition(|l| l.settles);
        let areas = |lines: Vec<Line>| lines.into_iter().map(|l| l.area).collect();
        (areas(settles), areas(other))
    }

    fn sense(code: &str, says: &str) -> Value {
        json!({"senses": [{"sense": "teams", "ok": false, "code": code, "says": says,
            "fix": "look", "actor": "agent-runnable"}]})
    }

    fn copy(name: &str, teams: Value) -> Value {
        json!({"name": name, "machine": name, "host": name, "here": name == "mini",
            "alive": name == "mini", "seen_s_ago": 5, "teams": teams})
    }

    fn holds(areas: &[String], area: &str) -> bool {
        areas.iter().any(|a| a == area)
    }

    #[test]
    fn a_sense_that_has_yet_to_connect_settles_and_one_that_names_a_fault_does_not() {
        let gone = sense(SENSE_DISCONNECTED, "sense-teams isn't connected");
        assert!(holds(&split(gone).0, "teams"));
        for code in [
            "sense_model_rejected",
            "sense_reports_error",
            "sense_message_unanswered",
            "sense_sends_unconfirmed",
        ] {
            assert!(holds(&split(sense(code, "a fault")).1, "teams"), "{code}");
        }
    }

    #[test]
    fn a_late_habit_settles_and_one_that_cannot_run_does_not() {
        let habit = |code: &str| {
            json!({"diagnostics": [{"severity": "error", "code": code,
                "actor": "agent-runnable", "repair": "look",
                "message": "the habit `heartbeat` has `cadence: soon`"}]})
        };
        assert!(holds(&split(habit(ouro_daemon::HABIT_LATE)).0, HABITS));
        assert!(holds(
            &split(habit(ouro_daemon::HABIT_CANNOT_RUN)).1,
            HABITS
        ));
    }

    #[test]
    fn a_sync_settles_unless_its_sign_in_or_this_daemons_push_was_refused() {
        let sync = |why: &str, at: Value, refused: bool| {
            json!({"started_ms": 1_000, "sync": {"problem": why, "at_ms": at,
                "push_failed": refused}})
        };
        let (slow, race) = ("git: no answer in 20 s", "git: rejected (fetch first)");
        assert!(holds(&split(sync(race, json!(900), true)).0, "sync"));
        assert!(holds(&split(sync(slow, json!(1_100), false)).0, "sync"));
        assert!(holds(&split(sync(race, json!(1_100), true)).1, "sync"));
        let old = sync("it last ran 4 h ago", Value::Null, false);
        assert!(holds(&split(old).0, "sync"));
        // Git is refused before it gets to push.
        for at in [900, 1_100] {
            let refused = sync("git: Permission denied (publickey)", json!(at), false);
            assert!(holds(&split(refused).1, "sync"), "{at}");
        }
    }

    #[test]
    fn copies_not_heard_yet_settle_and_notes_that_cannot_be_read_do_not() {
        let late = json!({"copies": [copy("mini", Value::Null), copy("studio", Value::Null)]});
        assert!(holds(&split(late.clone()).0, "copies"));
        let mut unreadable = late;
        unreadable["copies"][1]["unreadable"] = json!(true);
        assert!(holds(&split(unreadable).1, "copies"));
        let off = json!({"copies": {"off": "no_remote"}});
        assert!(holds(&split(off).1, "copies"));
        let waiting = |why: &str| json!({"waiting": [{"what": "task", "title": "Bins", "home": "studio", "why": why}]});
        assert!(holds(&split(waiting(NOTES_OUT_OF_REACH)).0, "waiting"));
        let unreadable = ouro_daemon::heart::copies::COPY_UNREADABLE;
        assert!(holds(&split(waiting(unreadable)).1, "waiting"));
    }

    #[test]
    fn answering_settles_only_while_the_copy_here_is_still_starting() {
        let ready = |name: &str| {
            let mut copy = copy(name, Value::Null);
            copy["alive"] = json!(true);
            copy["paused"] = json!(false);
            copy["people_senses"] = json!(["imessage"]);
            copy
        };
        let report = |here: Value, there: Value, code: &str| {
            json!({"copies": [here, there], "senses": [{"sense": "imessage", "ok": false,
                "code": code, "says": "a fault", "fix": "look", "actor": "agent-runnable"}]})
        };
        let with = |name: &str, field: &str, value: Value| {
            let mut copy = ready(name);
            copy[field] = value;
            copy
        };
        let none = |name: &str| with(name, "people_senses", json!([]));
        let gone = SENSE_DISCONNECTED;
        for here in [
            none("mini"),
            with("mini", "seen_s_ago", json!(200)),
            with("mini", "people_senses", json!(["teams"])),
        ] {
            let (settles, other) = split(report(here, ready("studio"), gone));
            assert!(holds(&settles, ANSWERING), "{other:?}");
        }
        // The other copy has the sense too, it connected after the last note, or doctor got no answer.
        for sense in [
            json!({"sense": "imessage", "ok": true, "says": "runs on studio, not here",
                "runs_on": "studio"}),
            json!({"sense": "imessage", "ok": true, "says": "connected"}),
            json!({"sense": "imessage", "ok": false, "says": "", "code": DAEMON_NOT_ANSWERING}),
        ] {
            let seen = json!({"copies": [none("mini"), ready("studio")], "senses": [sense]});
            assert!(holds(&split(seen).0, ANSWERING));
        }
        // An app on either machine that hasn't spoken since a restart has yet to.
        let missed = |name: &str, why: &str| {
            let mut copy = none(name);
            copy["apps"] = json!({"Porch": {"works": false, "why": why}});
            copy
        };
        let mut beside_teams = missed("studio", APP_NOT_YET);
        beside_teams["people_senses"] = json!(["teams"]);
        beside_teams["teams"] = json!({"verdict": {"kind": "held"}});
        for (here, there) in [
            (ready("mini"), beside_teams),
            (missed("mini", APP_NOT_YET), ready("studio")),
            (ready("mini"), missed("studio", APP_NOT_YET)),
            (missed("mini", APP_NOT_YET), missed("studio", APP_NOT_YET)),
        ] {
            let other = "sense_reports_error";
            assert!(holds(&split(report(here, there, other)).0, ANSWERING));
        }
        for (here, there, code) in [
            (ready("mini"), missed("studio", "no page"), gone),
            (missed("mini", APP_NOT_YET), none("studio"), gone),
            (none("mini"), ready("studio"), "sense_reports_error"),
            (with("mini", "paused", json!(true)), ready("studio"), gone),
            (ready("mini"), none("studio"), gone),
            (none("mini"), none("studio"), gone),
        ] {
            assert!(holds(&split(report(here, there, code)).1, ANSWERING));
        }
    }

    #[test]
    fn the_teams_bot_settles_unless_a_sign_in_is_refused() {
        let bot = |mut word: Value| {
            word["offers"] = json!("https://a");
            json!({"copies": [copy("mini", word), copy("studio", json!({"offers": "https://b"}))]})
        };
        let linking = json!({"why": "sense_unhealthy"});
        let (settles, other) = split(bot(linking));
        assert!(holds(&settles, "teams bot"), "{other:?}");
        let refused = json!({"why": "sense_unhealthy", "model_login_rejected": true});
        assert!(holds(&split(bot(refused)).1, "teams bot"));
    }
}
