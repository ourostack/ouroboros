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

#[test]
fn a_pause_moves_a_commands_limit_on_until_its_call_ends() {
    let home = tempfile::tempdir().unwrap();
    let limit = ShellLimit::new(100, home.path().join("limit"));
    let turn = limit.for_shell(Trust::Family);
    let at = |now_ms| Trust::of_shell(&turn, now_ms);
    assert_eq!((at(99), at(100)), (Ok(Trust::Family), LOST));

    limit.move_on(Duration::from_millis(50)).unwrap();
    assert_eq!((at(149), at(150)), (Ok(Trust::Family), LOST));
    // How long it has been paused in all, not since the last time.
    limit.move_on(Duration::from_millis(80)).unwrap();
    assert_eq!((at(179), at(180)), (Ok(Trust::Family), LOST));
    let guest = limit.for_shell(Trust::Stranger);
    assert_eq!(Trust::of_shell(&guest, 180), Err(Trust::Stranger));

    drop(limit);
    assert_eq!((at(99), at(100)), (Ok(Trust::Family), LOST));
    assert_eq!(home.path().read_dir().unwrap().count(), 0);
}

#[test]
fn a_command_cannot_give_itself_longer() {
    let home = tempfile::tempdir().unwrap();
    let limit = ShellLimit::new(100, home.path().join("limit"));
    let turn = limit.for_shell(Trust::Family);
    let file = file_of(&turn);
    limit.move_on(Duration::from_millis(50)).unwrap();
    let signed: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();

    let mut longer = signed.clone();
    longer["until"] = json!(9_000);
    let other = ShellLimit::new(100, home.path().join("other"));
    other.move_on(Duration::from_millis(8_900)).unwrap();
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

#[cfg(unix)]
#[test]
fn a_link_left_in_the_limits_place_is_replaced_and_not_written_through() {
    let home = tempfile::tempdir().unwrap();
    let limit = ShellLimit::new(100, home.path().join("limit"));
    let turn = limit.for_shell(Trust::Family);
    let precious = home.path().join("precious");
    std::fs::write(&precious, "keep").unwrap();
    std::os::unix::fs::symlink(&precious, file_of(&turn)).unwrap();
    limit.move_on(Duration::from_millis(50)).unwrap();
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
    limit.move_on(Duration::from_millis(50)).unwrap();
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
