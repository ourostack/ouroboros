//! A daily turn that finishes what it can of the asks people still have open.
//!
//! The now board shows each open part and who has it, and a card can say a part is finished, but
//! neither ticks a part or tells anybody. On 31 December 2026 one agent had 127 asks open with 267
//! open parts. 36 of those parts were finished, and the person had already been told about 22 of
//! them. Four earlier passes had read the same list and only reported on it.

use super::{ASKED, DAY_MS};
use ouro_arc::{
    ArcStore, KIND_HABITS, KIND_OBLIGATIONS, KIND_SCHEDULED_TASKS, Record, day_from_ms,
    parse_iso8601_utc_ms,
};
use ouro_core::Trust;

/// The habit an agent can define to do this its own way, or to pause it.
const OWN_HABIT: &str = "open-asks";
/// What each day's task id starts with.
const PREFIX: &str = "open-asks-";

/// Saves today's look, due now, unless there is one already, an earlier one still has to end, no
/// ask is over a day old, or the agent has an `open-asks` habit of its own. Says whether it saved
/// one.
pub(crate) fn start(arc: &ArcStore, now_ms: u64) -> ouro_arc::Result<bool> {
    let id = format!("{PREFIX}{}", day_from_ms(now_ms));
    if arc.get_scheduled_task(&id)?.is_some() || arc.get_record(KIND_HABITS, OWN_HABIT)?.is_some() {
        return Ok(false);
    }
    let unfinished = |r: &Record| {
        r.id.starts_with(PREFIX) && matches!(r.body["status"].as_str(), Some("active" | "running"))
    };
    if arc.list(KIND_SCHEDULED_TASKS)?.iter().any(unfinished) {
        return Ok(false);
    }
    let old = |made: &str| {
        parse_iso8601_utc_ms(made).map_or(true, |at| now_ms.saturating_sub(at) >= DAY_MS)
    };
    // An ask loses this status with its last part, so one with it, parts or none, is open.
    let waiting = arc
        .list(KIND_OBLIGATIONS)?
        .iter()
        .any(|r| r.body["status"] == ASKED && r.body["createdAt"].as_str().is_none_or(old));
    if !waiting {
        return Ok(false);
    }
    let task = arc.wake_task(
        id,
        "Finish what people are still waiting for".into(),
        include_str!("open_asks.md").trim().into(),
        // As every built-in habit runs: the agent's own round over its own promises.
        Trust::Family.as_str(),
        now_ms,
    );
    arc.create_scheduled_task(&task)?;
    Ok(true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// 2026-12-19T12:00:00Z.
    const NOW: u64 = 1_797_681_600_000;
    const ID: &str = "open-asks-2026-12-19";

    fn ask(made: &str) -> Value {
        json!({"status": "asked", "createdAt": made, "words": "book the boat",
               "steps": [{"step": "boat booked", "done": null}]})
    }

    fn store(body: &Value) -> (tempfile::TempDir, ArcStore) {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        arc.put_record(KIND_OBLIGATIONS, "boat", body).unwrap();
        (dir, arc)
    }

    #[test]
    fn an_ask_left_open_for_a_day_gets_one_look_a_day() {
        let (_dir, arc) = store(&ask("2026-12-18T11:00:00Z"));
        assert!(start(&arc, NOW).unwrap());
        let task = arc.get_scheduled_task(ID).unwrap().unwrap().body;
        assert_eq!(task.next_run_ms, Some(NOW));
        assert!(task.one_shot && task.target_sense.is_none());
        assert!(task.prompt.contains("whoever looks, finishes"));
        // The next hourly sweeps leave it alone, and so do later days until this one is over, so
        // an agent that couldn't work for a week has one look to do and not seven.
        for later in [60 * 60 * 1000, DAY_MS, 7 * DAY_MS] {
            assert!(!start(&arc, NOW + later).unwrap());
        }
        let record = arc.get_scheduled_task(ID).unwrap().unwrap();
        let mut over = serde_json::to_value(&record.body).unwrap();
        over["status"] = json!("completed");
        arc.cas_update(KIND_SCHEDULED_TASKS, ID, record.generation, &over)
            .unwrap();
        assert!(start(&arc, NOW + DAY_MS).unwrap());
    }

    #[test]
    fn an_ask_with_no_parts_written_down_counts_too() {
        let (_dir, arc) = store(
            &json!({"status": "asked", "createdAt": "2026-12-01T11:00:00Z",
            "words": "book the boat"}),
        );
        assert!(start(&arc, NOW).unwrap());
    }

    #[test]
    fn an_agent_with_nothing_waiting_starts_no_turn() {
        for body in [
            // Asked an hour ago.
            ask("2026-12-19T11:00:00Z"),
            // Kept.
            json!({"status": "kept", "createdAt": "2026-12-01T11:00:00Z", "words": "x"}),
            // A promise nobody asked for in parts.
            json!({"status": "pending", "createdAt": "2026-12-01T11:00:00Z", "content": "x"}),
        ] {
            let (_dir, arc) = store(&body);
            assert!(!start(&arc, NOW).unwrap(), "{body}");
            assert!(arc.get_scheduled_task(ID).unwrap().is_none());
        }
    }

    #[test]
    fn an_agents_own_open_asks_habit_takes_its_place() {
        let (_dir, arc) = store(&ask("2026-12-01T11:00:00Z"));
        arc.put_record(KIND_HABITS, OWN_HABIT, &json!({"status": "paused"}))
            .unwrap();
        assert!(!start(&arc, NOW).unwrap());
    }
}
