//! Which of doctor's red lines say nothing against the build that was just installed.
//!
//! An update is a restart, and a restart cuts off the push that was running and the notes the
//! agent's copies write each other. On a busy Mac both take long to come back, and putting the
//! release back is one more restart. So [`crate::auto_update`] asks here about these lines before
//! it does. Each answer comes from the facts in doctor's `data`. Where one is missing, the red
//! counts against the build.

use crate::auto_update::Doctor;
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
