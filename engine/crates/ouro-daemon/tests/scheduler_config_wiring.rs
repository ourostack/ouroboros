//! `agent.json`'s `scheduler` block: the one setting it takes, and the warning for each entry it
//! can't use, quiet hours from an older build among them.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_mind::diagnostics::codes;
use ouro_mind::{Bundle, SchedulerSettings};
use serde_json::{Value, json};

/// The idle minutes a bundle whose `scheduler` is `block` runs with, and its warnings.
fn load(block: Option<Value>) -> (u64, Vec<(String, String)>) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = json!({
        "name": "wired",
        "outward": {"provider": "synthetic", "model": "synthetic-outward"},
        "inner": {"provider": "synthetic", "model": "synthetic-inner"},
    });
    if let Some(block) = block {
        cfg["scheduler"] = block;
    }
    std::fs::write(dir.path().join("agent.json"), cfg.to_string()).unwrap();
    let bundle = Bundle::load(dir.path()).unwrap();
    let warnings = bundle
        .diagnostics()
        .iter()
        .filter(|d| d.code == codes::SCHEDULER_SETTINGS_INVALID)
        .map(|d| (d.message.clone(), d.repair.clone()))
        .collect();
    (bundle.agent.scheduler.detached_turn_idle_minutes, warnings)
}

#[test]
fn a_detached_turns_idle_limit_is_fifteen_minutes_unless_the_block_sets_another() {
    assert_eq!(SchedulerSettings::default().detached_turn_idle_minutes, 15);
    for (block, minutes) in [
        (None, 15),
        (Some(Value::Null), 15),
        (Some(json!({})), 15),
        (Some(json!({"detachedTurnIdleMinutes": 40})), 40),
        (Some(json!({"detached_turn_idle_minutes": 20})), 20),
    ] {
        assert_eq!(load(block), (minutes, vec![]));
    }
    for wrong in [json!(10), json!(1441), json!("40"), json!(false)] {
        let (minutes, warnings) = load(Some(json!({"detachedTurnIdleMinutes": wrong})));
        assert_eq!((minutes, warnings.len()), (15, 1));
    }
    let (minutes, warnings) = load(Some(json!(true)));
    assert_eq!((minutes, warnings.len()), (15, 1));
}

#[test]
fn quiet_hours_from_an_older_build_are_ignored_and_doctor_says_to_remove_them() {
    let (_, warnings) = load(Some(json!({"quietHours": {"startHour": 22, "endHour": 7}})));
    assert_eq!(
        warnings,
        [(
            "`scheduler.quietHours` in agent.json is not a scheduler setting and is ignored"
                .to_string(),
            "Remove `quietHours` from `scheduler`, which takes `detachedTurnIdleMinutes`."
                .to_string()
        )]
    );
}
