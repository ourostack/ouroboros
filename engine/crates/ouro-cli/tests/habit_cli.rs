//! `ouro-v2 habit list` and `habit create` in a made-up home with no Node program to be found:
//! what they print, what they refuse, and that a running agent takes up a new habit and runs it.

use crate::patience::until_some;
use ouro_arc::{ArcStore, KIND_HABITS};
use ouro_cli::{EXIT_DONE, EXIT_USAGE};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Agent {
    root: PathBuf,
    dir: tempfile::TempDir,
}

struct Ran {
    exit: i32,
    out: String,
    err: String,
}

impl Agent {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("AgentBundles/ada.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let agent = json!({"name": "ada", "outward": lane, "inner": lane, "desk": false});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Stay curious.").unwrap();
        Self { root, dir }
    }

    fn ouro(&self, args: &[&str]) -> Ran {
        let home = self.dir.path();
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(args)
            .args(["--agent", "ada"])
            .current_dir(home)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("PATH", home)
            .env_remove("OURO_AGENT_HOME")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        Ran {
            exit: out.status.code().unwrap(),
            out: String::from_utf8(out.stdout).unwrap(),
            err: String::from_utf8(out.stderr).unwrap(),
        }
    }

    fn json(&self, args: &[&str]) -> Value {
        let ran = self.ouro(&[args, &["--json"]].concat());
        assert_eq!(ran.exit, EXIT_DONE, "{args:?}: {}{}", ran.out, ran.err);
        serde_json::from_str(&ran.out).unwrap()
    }

    fn habit(&self, name: &str) -> Option<Value> {
        let listed = self.json(&["habit", "list"]);
        let all = listed["data"]["habits"].as_array().unwrap();
        all.iter().find(|h| h["name"] == name).cloned()
    }

    fn write(&self, file: &str, text: &str) {
        let habits = self.root.join("habits");
        std::fs::create_dir_all(&habits).unwrap();
        std::fs::write(habits.join(file), text).unwrap();
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|all| all.map(|e| e.unwrap().file_name().into_string().unwrap()))
        .map(Iterator::collect)
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn a_new_habit_is_written_once_and_listed() {
    let agent = Agent::new();
    let made = agent.ouro(&["habit", "create", "water-plants", "--cadence", "1d"]);
    let path = agent.root.join("habits/water-plants.md");
    assert_eq!(made.exit, EXIT_DONE, "{}", made.err);
    let shown = made.out.trim_end().strip_prefix("created: ").unwrap();
    assert_eq!(
        Path::new(shown).canonicalize().unwrap(),
        path.canonicalize().unwrap()
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.starts_with("---\ntitle: water-plants\ncadence: 1d\nstatus: active\ncreated: 2"),
        "{text}"
    );
    assert!(text.ends_with("\n---\n\nHabit: water-plants\n"), "{text}");

    let again = agent.ouro(&["habit", "create", "water-plants", "--cadence", "2h"]);
    assert_eq!(
        (again.exit, again.out.as_str()),
        (EXIT_DONE, "error: habit 'water-plants' already exists\n")
    );
    let said = agent.json(&["habit", "create", "water-plants"]);
    assert_eq!(said["data"]["created"], false);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert_eq!(names(&agent.root.join("habits")), ["water-plants.md"]);

    let listed = agent.ouro(&["habit", "list"]);
    assert_eq!(listed.exit, EXIT_DONE);
    assert_eq!(
        listed.out,
        "ax-review  cadence=weekly  status=active  lastRun=never\n\
         heartbeat  cadence=30m  status=active  lastRun=never\n\
         water-plants  cadence=1d  status=active  lastRun=never\n"
    );
    assert!(!agent.root.join("state/ouro.db").exists());
}

#[test]
fn a_habit_with_no_cadence_has_none_the_scheduler_could_misread() {
    let agent = Agent::new();
    agent.json(&["habit", "create", "sketch"]);
    let habit = agent.habit("sketch").unwrap();
    assert_eq!(
        (&habit["cadence"], &habit["status"]),
        (&Value::Null, &json!("active"))
    );
}

#[test]
fn a_built_in_habit_is_never_replaced_by_an_empty_one() {
    let agent = Agent::new();
    let said = agent.json(&["habit", "create", "heartbeat", "--cadence", "1h"]);
    assert_eq!(said["data"]["created"], false);
    assert!(!agent.root.join("habits").exists());
}

#[test]
fn what_could_never_run_is_refused_and_writes_nothing() {
    let agent = Agent::new();
    for args in [
        &["habit", "create", "../escape"][..],
        &["habit", "create", ".hidden"],
        &["habit", "create", "two words"],
        &["habit", "create", "readme"],
        &["habit", "create", "rain-log"],
        &["habit", "create", "walk", "--cadence", "sometimes"],
        &["habit", "create", "walk", "--cadence", "0 4 * *\n*"],
        &["habit", "create"],
    ] {
        let ran = agent.ouro(args);
        assert_eq!(ran.exit, EXIT_USAGE, "{args:?}: {}", ran.out);
        assert!(ran.err.contains("Fix:"), "{}", ran.err);
    }
    assert!(!agent.root.join("habits").exists());
}

#[test]
fn a_file_that_cant_run_says_why_and_notes_are_left_out() {
    let agent = Agent::new();
    agent.write("loose.md", "Just some words.");
    agent.write("odd.md", "---\ncadence: sometimes\n---\nGo.");
    agent.write(
        "walk.md",
        "---\ncadence: 2h\nstatus: paused\nlastRun: 2026-03-27T10:00:00.000Z\n---\nGo.",
    );
    agent.write("README.md", "How these work.");
    let listed = agent.ouro(&["habit", "list"]).out;
    for line in [
        "loose  cadence=none  status=degraded  degradedReason=no_frontmatter  lastRun=never\n",
        "odd  cadence=sometimes  status=degraded  degradedReason=invalid_cadence  lastRun=never\n",
        "walk  cadence=2h  status=paused  lastRun=2026-03-27T10:00:00Z\n",
    ] {
        assert!(listed.contains(line), "{listed}");
    }
    assert!(!listed.contains("README"), "{listed}");
}

/// The database keeps a habit whose file is gone until the daemon's next look, and a cancelled
/// one stays cancelled whatever its file says.
#[test]
fn the_list_is_what_the_scheduler_will_go_by() {
    let agent = Agent::new();
    agent.write("gone.md", "---\ncadence: 2h\n---\nGo.");
    agent.write("over.md", "---\ncadence: 2h\nstatus: cancelled\n---\nGo.");
    let store = ArcStore::open_bundle(&agent.root).unwrap();
    ouro_arc::sync_bundle_habits_dir(&agent.root, &store).unwrap();
    let saved = json!({"id": "saved", "title": "Saved", "cadence": "3h"});
    store.put_record(KIND_HABITS, "saved", &saved).unwrap();
    std::fs::remove_file(agent.root.join("habits/gone.md")).unwrap();
    agent.write("over.md", "---\ncadence: 2h\n---\nGo.");
    assert_eq!(agent.habit("gone"), None);
    assert_eq!(agent.habit("over").unwrap()["status"], "cancelled");
    assert_eq!(agent.habit("saved").unwrap()["cadence"], "3h");
}

struct Running(Agent);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.ouro(&["down"]);
    }
}

#[test]
fn a_running_agent_takes_up_a_new_habit_and_runs_it() {
    let agent = Running(Agent::new());
    agent.0.json(&["up", "--synthetic"]);
    agent
        .0
        .json(&["habit", "create", "water-plants", "--cadence", "1d"]);
    let store = ArcStore::open_bundle(&agent.0.root).unwrap();
    until_some("the daemon stores the new habit", || {
        store.get_record(KIND_HABITS, "water-plants").unwrap()
    });
    until_some("the new habit runs", || {
        let habit = agent.0.habit("water-plants").unwrap();
        habit["last_run"].as_str().map(str::to_owned)
    });
}
