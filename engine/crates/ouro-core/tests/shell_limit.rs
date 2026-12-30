//! What a command's `ouro mcp call` makes of its time limit. `mcp-call-from-a-shell.test.ts` holds
//! the TypeScript reader to the same fixture.

use ouro_core::exec::Trust;
use ouro_core::shell_limit::ShellLimit;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

const LOST: Result<Trust, Trust> = Err(Trust::Friend);

fn file_of(turn: &str) -> PathBuf {
    let turn: Value = serde_json::from_str(turn).unwrap();
    turn["moved"]["file"].as_str().unwrap().into()
}

/// The limit is now `until_ms`, as Ouro says once a command goes on.
fn moves_to(limit: &ShellLimit, until_ms: u64) {
    limit.stops_in(Duration::ZERO, false, until_ms).unwrap();
}

#[test]
fn a_command_keeps_its_turns_trust_for_as_long_as_ouro_lets_it_run() {
    let home = tempfile::tempdir().unwrap();
    let limit = ShellLimit::new(120_000, home.path().join("limit"));
    let turn = limit.for_shell(Trust::Family);
    let at = |now_ms| Trust::of_shell(&turn, now_ms);
    let ends_at = |ms| assert_eq!((at(ms - 1), at(ms)), (Ok(Trust::Family), LOST));
    let says = |left_s, paused, now_ms| {
        let left = Duration::from_secs(left_s);
        limit.stops_in(left, paused, now_ms).unwrap();
    };
    says(110, false, 10_000);
    assert!(!file_of(&turn).exists(), "nothing had moved");
    ends_at(120_000);

    // Paused, and then the computer sleeps for an hour: none of its time goes by.
    says(110, true, 10_000);
    says(110, true, 3_610_000);
    assert_eq!(at(3_610_000), Ok(Trust::Family), "Windows lets it run on");
    let runs = |from: u64, to: u64, end: u64| {
        for now_ms in (from..to).step_by(5_000) {
            says((end - now_ms) / 1_000, false, now_ms);
            assert_eq!(at(now_ms + 4_999), Ok(Trust::Family), "{now_ms}");
        }
    };
    runs(3_610_000, 3_720_000, 3_720_000);
    ends_at(3_720_000);
    // A second pause with no sleep, near its end.
    for now_ms in (3_719_000..3_800_000).step_by(1_000) {
        says(1, true, now_ms);
        assert_eq!(at(now_ms + 1_000), Ok(Trust::Family), "{now_ms}");
    }
    says(1, false, 3_800_000);
    ends_at(3_801_000);
    // The computer sleeps while it runs.
    says(1, false, 9_000_000);
    ends_at(9_001_000);

    let guest = limit.for_shell(Trust::Stranger);
    assert_eq!(Trust::of_shell(&guest, 9_001_000), Err(Trust::Stranger));
    drop(limit);
    ends_at(120_000);
    assert_eq!(home.path().read_dir().unwrap().count(), 0);
}

#[test]
fn a_command_cannot_give_itself_longer() {
    let home = tempfile::tempdir().unwrap();
    let limit = ShellLimit::new(100, home.path().join("limit"));
    let turn = limit.for_shell(Trust::Family);
    let file = file_of(&turn);
    moves_to(&limit, 1_000);
    let signed: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();

    let mut longer = signed.clone();
    longer["until"] = json!(9_000);
    let other = ShellLimit::new(100, home.path().join("other"));
    moves_to(&other, 9_000);
    let anothers = std::fs::read_to_string(file_of(&other.for_shell(Trust::Family))).unwrap();
    for wrote in [
        longer.to_string(),
        anothers,
        r#"{"until":9000}"#.into(),
        r#"{"until":9000,"signature":"AAAA"}"#.into(),
        "{".into(),
        String::new(),
        format!("{}{signed}", " ".repeat(2_000)),
    ] {
        std::fs::write(&file, &wrote).unwrap();
        assert_eq!(Trust::of_shell(&turn, 120), LOST, "{wrote}");
        assert_eq!(Trust::of_shell(&turn, 99), Ok(Trust::Family), "{wrote}");
    }
    // Missing, or something else in its place.
    std::fs::remove_file(&file).unwrap();
    assert_eq!(Trust::of_shell(&turn, 120), LOST);
    std::fs::create_dir(&file).unwrap();
    assert_eq!(Trust::of_shell(&turn, 120), LOST);
    std::fs::remove_dir(&file).unwrap();
    for moved in [json!(null), json!({"file": file}), json!({"key": "x"})] {
        let turn = json!({"trust": "family", "until": 100, "moved": moved});
        assert_eq!(Trust::of_shell(&turn.to_string(), 120), LOST, "{turn}");
    }
}

/// Ouro can't tell a copy of its own words from the first writing, so none of them says much.
#[test]
fn a_copy_put_back_after_the_call_counts_for_seconds_at_most() {
    let home = tempfile::tempdir().unwrap();
    let limit = ShellLimit::new(100, home.path().join("limit"));
    let turn = limit.for_shell(Trust::Family);
    let file = file_of(&turn);
    let mut copies = Vec::new();
    for (left_s, paused) in [(3_600, true), (3_600, false), (1, false)] {
        let left = Duration::from_secs(left_s);
        limit.stops_in(left, paused, 1_000_000).unwrap();
        copies.push(std::fs::read(&file).unwrap());
    }
    drop(limit);
    assert_eq!(Trust::of_shell(&turn, 1_000_000), LOST);
    std::fs::create_dir(file.parent().unwrap()).unwrap();
    for copy in copies {
        std::fs::write(&file, copy).unwrap();
        assert_eq!(Trust::of_shell(&turn, 1_020_000), LOST);
    }
}

#[cfg(unix)]
#[test]
fn a_link_left_in_the_limits_place_is_replaced_and_not_written_through() {
    let home = tempfile::tempdir().unwrap();
    let limit = ShellLimit::new(100, home.path().join("limit"));
    let turn = limit.for_shell(Trust::Family);
    let precious = home.path().join("precious");
    std::fs::write(&precious, "keep").unwrap();
    std::os::unix::fs::symlink(&precious, file_of(&turn)).unwrap();
    moves_to(&limit, 1_000);
    assert_eq!(std::fs::read_to_string(&precious).unwrap(), "keep");
    assert_eq!(Trust::of_shell(&turn, 120), Ok(Trust::Family));
}

#[test]
fn without_a_folder_the_first_limit_stands() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("file");
    std::fs::write(&file, "").unwrap();
    let limit = ShellLimit::new(100, file.join("limit"));
    assert!(limit.dir().is_none());
    moves_to(&limit, 1_000);
    let turn = limit.for_shell(Trust::Family);
    assert_eq!(Trust::of_shell(&turn, 99), Ok(Trust::Family));
    assert_eq!(Trust::of_shell(&turn, 120), LOST);
}

#[test]
fn the_limit_both_engines_read_is_read_here() {
    let home = tempfile::tempdir().unwrap();
    let shared: Value =
        serde_json::from_str(include_str!("fixtures/moved-shell-limit.json")).unwrap();
    let file = home.path().join("until.json");
    std::fs::write(&file, shared["file"].to_string()).unwrap();
    let moved = json!({"file": file, "key": shared["key"]});
    let turn = json!({"trust": "family", "until": 1, "moved": moved}).to_string();
    let until_ms = shared["file"]["until"].as_u64().unwrap();
    assert_eq!(Trust::of_shell(&turn, until_ms - 1), Ok(Trust::Family));
    assert_eq!(Trust::of_shell(&turn, until_ms), LOST);
}
