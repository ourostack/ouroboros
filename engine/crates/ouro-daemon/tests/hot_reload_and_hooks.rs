// The hook tests that run shell scripts are Unix-only; elsewhere their helpers go unused.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

//! A running daemon picks up bundle edits between turns without a restart, keeps its last good
//! bundle when an edit is broken, and runs `turnStart`, `preToolUse` and plugin hooks.

use ouro_arc::parse_iso8601_utc_ms;
use ouro_core::exec::Alive;
use ouro_core::{
    CancelToken, ManualClock, Message, ModelError, ModelExecutor, ModelRequest, ModelStream, Trust,
};
use ouro_daemon::{BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, TurnRequest};
use ouro_hands::plugins::tree_digest;
use ouro_mind::LaneName;
use ouro_mind::bundle::BUNDLE_RELOAD_REJECTED;
use ouro_mind::prompt::turn_context_of;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn agent_json() -> serde_json::Value {
    json!({
        "name": "synthetic",
        "humanFacing": {"provider": "synthetic", "model": "synthetic-1"},
        "agentFacing": {"provider": "synthetic", "model": "synthetic-1"},
        "senses": {"cli": {"enabled": true}},
    })
}

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("synthetic.ouro");
    write(&root, "agent.json", &agent_json().to_string());
    write(&root, "psyche/SOUL.md", "I keep promises.");
    root
}

#[derive(Default)]
struct Capturing {
    seen: Mutex<Vec<ModelRequest>>,
}

impl Capturing {
    fn system(&self) -> String {
        let seen = self.seen.lock().unwrap();
        let last = seen.last().expect("the model was called");
        last.system.iter().map(|b| b.text.as_str()).collect()
    }

    fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

impl ModelExecutor for Capturing {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        self.seen.lock().unwrap().push(r.clone());
        SyntheticModel.complete(r, c)
    }
}

fn events(d: &Daemon) -> Vec<String> {
    d.telemetry().into_iter().map(|e| e.name).collect()
}

#[cfg(unix)]
#[test]
fn preparation_names_the_delayed_startup_hook_without_recording_contents() {
    for phase in ["control", "sessionStart", "turnStart"] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        if phase != "control" {
            write(
                &root,
                "hooks.json",
                &json!({"hooks": [{
                    "event": phase,
                    "action": {"command": "sh", "args": ["-c", "sleep 0.15"]}
                }]})
                .to_string(),
            );
        }
        let d = Daemon::open(&root).unwrap();
        // Use the durable sink, not the test probe that keeps original attributes.
        d.run_turn(
            &TurnRequest::new("private-session", "private-message"),
            &SyntheticModel,
        )
        .unwrap();
        let measured = d
            .telemetry()
            .into_iter()
            .find(|e| e.name == "turn_preparation")
            .unwrap();
        let started = d.telemetry().into_iter().find(|e| e.name == "turn_start");
        assert_eq!(measured.attrs["turn_id"], started.unwrap().attrs["turn_id"]);
        let phases = &measured.attrs["phases_ms"];
        for name in ["desk", "board", "session_start_hooks", "turn_start_hooks"] {
            assert!(phases[name].is_u64(), "{measured:?}");
        }
        if phase != "control" {
            let delayed = if phase == "sessionStart" {
                "session_start_hooks"
            } else {
                "turn_start_hooks"
            };
            // The fixture holds this hook for 150 ms; a much smaller measure names the wrong work.
            assert!(phases[delayed].as_u64().unwrap() >= 100, "{measured:?}");
        }
        let stored = serde_json::to_string(&measured).unwrap();
        assert_eq!(measured.attrs["session_id"], "private-session");
        assert!(!stored.contains("private-message"));
        println!("startup control={phase}: {stored}");
    }
}

/// A turn that starts again with more of what the person wrote leaves nothing of the try it ended,
/// and doesn't wait for that try's hooks.
#[cfg(unix)]
#[test]
fn a_turn_that_may_not_ask_keeps_nothing_and_ends_its_hooks() {
    for hook in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let began = dir.path().join("began");
        if hook {
            let script = format!("touch {}; sleep 3600", began.display());
            let action = json!({"command": "sh", "args": ["-c", script]});
            let hooks = json!({"hooks": [{
                "event": "turnStart", "timeout_ms": 3_600_000, "action": action
            }]});
            write(&root, "hooks.json", &hooks.to_string());
        }
        let d = Daemon::open(&root).unwrap();
        let model = Capturing::default();
        let cancel = CancelToken::new();
        cancel.hold_until(|| false);
        let report = std::thread::scope(|threads| {
            threads.spawn(|| {
                if hook {
                    crate::patience::until("the hook to begin", || began.exists());
                    cancel.cancel();
                }
            });
            let request = TurnRequest::new("s", "half of it");
            d.run_turn_unjournaled(&request, &model, cancel.clone())
        });
        assert_eq!(report.unwrap().status, "cancelled");
        assert_eq!(model.calls(), 0);
        if hook {
            write(&root, "hooks.json", &json!({"hooks": []}).to_string());
        }
        d.run_turn(&TurnRequest::new("s", "all of it"), &model)
            .unwrap();
        let asked = serde_json::to_string(&model.seen.lock().unwrap()[0].messages).unwrap();
        assert!(asked.contains("all of it") && !asked.contains("half of it"));
    }
}

/// The time it waits for the person to finish writing isn't counted as work.
#[test]
fn the_wait_for_a_person_to_finish_is_its_own_step_of_getting_ready() {
    let dir = tempfile::tempdir().unwrap();
    let d = Daemon::open(bundle(dir.path())).unwrap();
    let cancel = CancelToken::new();
    cancel.hold_until(|| {
        std::thread::sleep(std::time::Duration::from_millis(150));
        true
    });
    let model = Capturing::default();
    d.run_turn_unjournaled(&TurnRequest::new("s", "hello"), &model, cancel)
        .unwrap();
    assert_eq!(model.calls(), 1);
    let ready = d.telemetry().into_iter();
    let ready = ready.filter(|event| event.name == "turn_preparation");
    let ready: Vec<_> = ready.collect();
    assert_eq!(ready.len(), 1);
    assert!(ready[0].attrs["phases_ms"]["quiet"].as_u64().unwrap() >= 150);
}

#[test]
fn psyche_edits_reach_the_next_turn_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Daemon::open(&root).unwrap();
    let model = Capturing::default();
    d.run_turn(&TurnRequest::new("s", "hello"), &model).unwrap();
    assert!(model.system().contains("I keep promises."));

    write(&root, "psyche/SOUL.md", "I keep every promise I make.");
    d.run_turn(&TurnRequest::new("s", "hello again"), &model)
        .unwrap();
    assert!(model.system().contains("I keep every promise I make."));
    assert!(events(&d).contains(&"bundle_reloaded".to_string()));
    let soul = d.bundle().psyche.iter().find(|f| f.name == "SOUL.md");
    assert_eq!(soul.unwrap().content, "I keep every promise I make.");
}

#[test]
fn a_skill_added_while_the_daemon_runs_loads_at_the_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Daemon::open(&root).unwrap();
    let load = r#"/tool load_skill {"name":"expenses"}"#;
    let before = d
        .run_turn(&TurnRequest::new("s", load), &SyntheticModel)
        .unwrap();
    assert!(before.text.contains("unknown skill"), "{}", before.text);

    write(
        &root,
        "skills/expenses/SKILL.md",
        "---\nname: expenses\ndescription: Files expense reports.\n---\nAttach every receipt.\n",
    );
    let after = d
        .run_turn(&TurnRequest::new("s", load), &SyntheticModel)
        .unwrap();
    assert!(after.text.contains("# Skill: expenses"), "{}", after.text);
    assert!(d.extensions().skill_names().contains(&"expenses".into()));
}

#[test]
fn every_turn_is_told_its_skills_and_when_each_is_for() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Daemon::open(&root).unwrap();
    let model = Capturing::default();
    let told = |text: &str| {
        d.run_turn(&TurnRequest::new("s", text), &model).unwrap();
        model.system()
    };
    let skill = "---\nname: expenses\ndescription: Use when someone paid for something, or asks what they spent. Not for budgets.\n---\nAttach every receipt.\n";
    let line = "\n- expenses: someone paid for something, or asks what…";
    let first = told("hello");
    assert!(!first.contains("expenses"));

    // One that joins leaves the cached prefix as it was, and the conversation is told of it once.
    write(&root, "skills/expenses/SKILL.md", skill);
    for text in ["hello", "again"] {
        assert_eq!(told(text), first);
        let sent = model.seen.lock().unwrap().last().unwrap().clone();
        let sent: Vec<&str> = sent.messages.iter().filter_map(turn_context_of).collect();
        assert_eq!(sent.concat().matches(line).count(), 1, "{sent:?}");
        assert!(!sent.concat().contains("Attach every receipt."), "{sent:?}");
    }
    let other = TurnRequest::new("other", "hello");
    d.run_turn(&other, &model).unwrap();
    let sent = model.seen.lock().unwrap().last().unwrap().clone();
    let block = sent.messages.last().and_then(turn_context_of).unwrap();
    assert!(block.contains(line), "{block}");

    write(
        &root,
        "skills/expenses/SKILL.md",
        &skill.replace("paid for", "bought"),
    );
    let edited = told("hello");
    assert!(edited.contains("\n- expenses: someone bought something"));
    // A new start lists it with the rest, and says nothing more.
    let d = Daemon::open(&root).unwrap();
    d.run_turn(&TurnRequest::new("new", "hello"), &model)
        .unwrap();
    assert_eq!(model.system(), edited);
    let sent = model.seen.lock().unwrap().last().unwrap().clone();
    let block = sent.messages.last().and_then(turn_context_of).unwrap();
    assert!(!block.contains("expenses"), "{block}");

    std::fs::remove_file(root.join("skills/expenses/SKILL.md")).unwrap();
    d.run_turn(&TurnRequest::new("new", "hello"), &model)
        .unwrap();
    assert!(!model.system().contains("expenses"));
}

/// A Family sender's turn in a group with someone unknown in it is sent its earlier Family turns
/// without their context, so what only those said has to be said again.
#[test]
fn a_family_turn_in_a_group_with_an_unknown_member_is_told_again_of_a_late_skill() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Daemon::open(&root).unwrap();
    let model = Capturing::default();
    let told = |trust: Trust, text: &str| {
        let mut req = TurnRequest::new("chat:orchard-group", text);
        req.trust = trust;
        req.group = Some(Default::default());
        d.run_turn(&req, &model).unwrap();
        let sent = model.seen.lock().unwrap().last().unwrap().clone();
        let sent: Vec<&str> = sent.messages.iter().filter_map(turn_context_of).collect();
        sent.concat()
            .matches("\n- expenses: Files receipts.")
            .count()
    };
    assert_eq!(told(Trust::Family, "hello"), 0);
    let skill = "---\nname: expenses\ndescription: Files receipts.\n---\nAttach each one.\n";
    write(&root, "skills/expenses/SKILL.md", skill);
    for text in ["hello again", "and again"] {
        assert_eq!(told(Trust::Family, text), 1);
    }
    // It is sent the whole of a turn of lower trust, so what that one said isn't said again.
    assert_eq!(told(Trust::Acquaintance, "hi all"), 1);
    assert_eq!(told(Trust::Family, "hello, you"), 1);
}

/// Loads the skill `expenses` when a habit's prompt asks it to, and keeps what the habit was sent.
#[derive(Default)]
struct LoadsExpenses(Mutex<String>);

impl ModelExecutor for LoadsExpenses {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        let mut r = r.clone();
        let habit = (r.messages.iter()).any(|m| m.text().contains("File expenses."));
        let asked = r
            .messages
            .last()
            .is_some_and(|m| m.text().contains("File expenses."));
        if asked {
            r.messages = vec![Message::user_text(
                r#"/tool load_skill {"name":"expenses"}"#,
            )];
        }
        if habit {
            let sent = format!("{:?}{:?}", r.system, r.messages);
            self.0.lock().unwrap().push_str(&sent);
        }
        SyntheticModel.complete(&r, c)
    }
}

#[test]
fn a_habit_the_agent_runs_by_hand_has_the_skills_of_now() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let habit = "---\ntitle: File\ncadence: 1h\nstatus: active\n---\nFile expenses.\n";
    write(&root, "habits/file.md", habit);
    let d = Daemon::open(&root).unwrap();
    let model = Arc::new(LoadsExpenses::default());
    let run = |text: &str| {
        let mut req = TurnRequest::new("s", text);
        req.trust = Trust::Family;
        let none = CancelToken::new();
        d.run_turn_unjournaled_arc(&req, model.clone(), none)
            .unwrap()
            .text
    };
    run("hello");
    write(
        &root,
        "skills/expenses/SKILL.md",
        "---\nname: expenses\ndescription: Files expense reports.\n---\nAttach every receipt.\n",
    );
    let said = run(r#"/tool run_habit_now {"id":"file"}"#);
    assert!(said.contains("completed"), "{said}");
    let seen = model.0.lock().unwrap();
    assert!(seen.contains("Attach every receipt."), "{seen}");
    assert!(
        seen.contains("- expenses: Files expense reports."),
        "{seen}"
    );
}

/// Writes a habit once its turn is under way, as an agent that runs one it just made does, and
/// keeps what each request asked.
struct WritesHabit(std::path::PathBuf, &'static str, Mutex<String>);

impl ModelExecutor for WritesHabit {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        let head = "---\ntitle: Tidy\ncadence: 1d\nstatus: active\n---\n";
        write(&self.0, "habits/tidy.md", &format!("{head}{}\n", self.1));
        let asked = format!("{:?}", r.messages);
        self.2.lock().unwrap().push_str(&asked);
        SyntheticModel.complete(r, c)
    }
}

#[test]
fn a_habit_written_in_a_turn_can_be_run_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Daemon::open(&root).unwrap();
    // A new habit, then the same one with its text changed.
    for text in ["Tidy the notes.", "Tidy the photos."] {
        let mut req = TurnRequest::new("s", r#"/tool run_habit_now {"id":"tidy"}"#);
        req.trust = Trust::Family;
        let none = CancelToken::new();
        let model = Arc::new(WritesHabit(root.clone(), text, Mutex::default()));
        let turn = d.run_turn_unjournaled_arc(&req, model.clone(), none);
        let said = turn.unwrap().text;
        assert!(said.contains("completed"), "{said}");
        let asked = model.2.lock().unwrap();
        assert!(asked.contains(text), "{asked}");
    }
}

#[test]
fn a_habit_added_or_paused_while_the_daemon_runs_reaches_the_scheduler() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let habit = |status: &str, body: &str| {
        format!("---\ncadence: 30m\nstatus: {status}\nlastRun: 2026-12-10T08:00:00Z\n---\n{body}\n")
    };
    write(&root, "habits/pulse.md", &habit("active", "Check pulse."));
    let t0815 = parse_iso8601_utc_ms("2026-12-10T08:15:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(t0815));
    let d = Arc::new(Daemon::open(&root).unwrap().with_clock(clock.clone()));
    let model = Arc::new(Capturing::default());
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&d),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    assert!(scheduler.tick().habits_ran.is_empty());

    write(&root, "habits/pulse.md", &habit("paused", "Check pulse."));
    write(
        &root,
        "habits/standup.md",
        &habit("active", "Prepare standup."),
    );
    d.run_turn(&TurnRequest::new("s", "hello"), model.as_ref())
        .unwrap();

    clock.advance(15 * 60_000);
    assert_eq!(scheduler.tick().habits_ran, vec!["standup"]);
}

#[test]
fn a_broken_agent_json_keeps_the_agent_running_on_its_last_good_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Daemon::open(&root).unwrap();
    write(&root, "agent.json", "{\"name\": \"synthetic\",");
    let r = d
        .run_turn(&TurnRequest::new("s", "still there?"), &SyntheticModel)
        .unwrap();
    assert!(r.text.contains("still there?"), "{}", r.text);
    assert_eq!(d.bundle().agent.name, "synthetic");
    let why = d.bundle().diagnostic(BUNDLE_RELOAD_REJECTED).unwrap();
    assert!(why.message.contains("agent.json"), "{}", why.message);
    assert!(events(&d).contains(&"bundle_reload_rejected".to_string()));
    let doctor = d.doctor();
    let codes: Vec<&str> = doctor["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert!(codes.contains(&BUNDLE_RELOAD_REJECTED), "{codes:?}");

    write(&root, "agent.json", &agent_json().to_string());
    d.run_turn(&TurnRequest::new("s", "fixed"), &SyntheticModel)
        .unwrap();
    assert!(d.bundle().diagnostic(BUNDLE_RELOAD_REJECTED).is_none());
}

#[cfg(unix)]
#[test]
fn turn_start_hooks_add_context_or_stop_the_prompt_before_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    write(
        &root,
        "hooks.json",
        &json!({"hooks": {"UserPromptSubmit": [{"hooks": [{
            "type": "command",
            "command": "echo 'The quarterly report is due Friday.'"
        }]}]}})
        .to_string(),
    );
    let d = Daemon::open(&root).unwrap();
    let model = Capturing::default();
    d.run_turn(&TurnRequest::new("s", "what is due?"), &model)
        .unwrap();
    let seen = model.seen.lock().unwrap().last().cloned().unwrap();
    let user = seen.messages.last().unwrap();
    let evidence = turn_context_of(user).unwrap_or_default();
    assert!(
        evidence.contains("The quarterly report is due Friday."),
        "{evidence}"
    );

    // Edited between turns, the hook now stops the prompt: the model is never called.
    write(
        &root,
        "hooks.json",
        &json!({"hooks": [{"event": "turnStart",
            "action": {"decision": "block", "reason": "payroll questions go to the payroll agent"}}]})
        .to_string(),
    );
    let calls = model.calls();
    let r = d
        .run_turn(&TurnRequest::new("s", "what is my salary?"), &model)
        .unwrap();
    assert_eq!(
        r.text,
        "blocked by hook: payroll questions go to the payroll agent"
    );
    assert_eq!(model.calls(), calls);
    // The hook said that, not the agent.
    let listed = d.arc_store().unwrap().timeline(&Default::default());
    let newest = &listed.unwrap()[0];
    assert_eq!(newest.kind, ouro_arc::MomentKind::Received);
    assert_eq!(newest.text, "what is my salary?");
}

#[cfg(unix)]
#[test]
fn a_pinned_plugins_hooks_run_from_its_own_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let plugin = root.join("plugins/desk-guard");
    write(
        &plugin,
        "plugin.json",
        &json!({"name": "desk-guard", "version": "1.0.0", "description": "Guards the desk.",
            "hooks": "hooks/hooks.json"})
        .to_string(),
    );
    write(
        &plugin,
        "hooks/hooks.json",
        &json!({"hooks": {"PreToolUse": [{"matcher": "desk_record_write", "hooks": [{
            "type": "command",
            "command": "sh \"${CLAUDE_PLUGIN_ROOT}/guard.sh\""
        }]}]}})
        .to_string(),
    );
    write(
        &plugin,
        "guard.sh",
        "echo 'the desk is frozen for the audit' >&2\nexit 2\n",
    );
    write(
        &root,
        "plugins.lock.json",
        &json!({"version": 1, "plugins": {"desk-guard": {
            "source": "https://example.invalid/desk-guard.git",
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "sha256": tree_digest(&plugin).unwrap()
        }}})
        .to_string(),
    );
    let d = Daemon::open(&root).unwrap();
    assert!(
        d.extensions().plugin_diagnostics.is_empty(),
        "{:?}",
        d.extensions().plugin_diagnostics
    );
    let r = d
        .run_turn(
            &TurnRequest::new("s", r#"/tool desk_record_write {"text":"nope"}"#),
            &SyntheticModel,
        )
        .unwrap();
    assert!(
        r.text.contains("the desk is frozen for the audit"),
        "{}",
        r.text
    );
    assert!(!root.join("desk/_record/diary").exists());
    assert_eq!(d.doctor()["hooks"]["count"], 1);
}

#[test]
fn a_plugin_hooks_file_that_does_not_load_is_skipped_and_reported() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let mut pins = serde_json::Map::new();
    for (name, hooks) in [("quiet", "{}"), ("broken", r#"{"hooks": 7}"#)] {
        let plugin = root.join("plugins").join(name);
        write(
            &plugin,
            "plugin.json",
            &json!({"name": name, "version": "1.0.0", "description": "A plugin.",
                "hooks": "hooks.json"})
            .to_string(),
        );
        write(&plugin, "hooks.json", hooks);
        pins.insert(
            name.into(),
            json!({
                "source": format!("https://example.invalid/{name}.git"),
                "commit": "0123456789abcdef0123456789abcdef01234567",
                "sha256": tree_digest(&plugin).unwrap()
            }),
        );
    }
    write(
        &root,
        "plugins.lock.json",
        &json!({"version": 1, "plugins": pins}).to_string(),
    );
    let d = Daemon::open(&root).unwrap();
    let r = d
        .run_turn(&TurnRequest::new("s", "hello"), &SyntheticModel)
        .unwrap();
    assert!(r.text.contains("hello"), "{}", r.text);
    assert!(events(&d).contains(&"plugin_hooks_skipped".to_string()));
    let doctor = d.doctor();
    let hooks = &doctor["hooks"];
    assert_eq!(hooks["count"], 0);
    let skipped = hooks["skipped_plugins"].as_array().unwrap();
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert_eq!(skipped[0]["plugin"], "broken");
    // The turn goes on without the plugin's hooks, so doctor has to be the one to say so.
    assert_eq!(doctor["ok"], false);
    let checks = doctor["checks"].as_array().unwrap();
    let check = checks.iter().find(|c| c["check"] == "hooks_load").unwrap();
    assert_eq!(check["ok"], false);
    let found = doctor["diagnostics"].as_array().unwrap();
    let named = found
        .iter()
        .find(|x| x["code"] == "plugin_hooks_skipped")
        .unwrap();
    assert_eq!(named["severity"], "error");
    assert!(
        named["message"].as_str().unwrap().contains("`broken`"),
        "{named}"
    );
}

#[test]
fn a_repaired_pin_lockfile_or_plugin_works_from_the_next_turn_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let plugin = root.join("plugins/fake-1");
    let manifest = json!({"name": "fake-1", "version": "1.0.0", "description": "test"}).to_string();
    let skill = "---\nname: listen\ndescription: test\n---\nthe skill's own words\n";
    write(&plugin, "plugin.json", &manifest);
    write(&plugin, "skills/listen/SKILL.md", skill);
    let digest = tree_digest(&plugin).unwrap();
    let lock = |sha256: &str| {
        let pin = json!({"source": "test", "commit": "1".repeat(40), "sha256": sha256});
        let text = json!({"version": 1, "plugins": {"fake-1": pin}}).to_string();
        write(&root, "plugins.lock.json", &text);
    };
    lock(&"2".repeat(64));
    let d = Daemon::open(&root).unwrap();
    let turn = || {
        let load = TurnRequest::new("s", r#"/tool load_skill {"name":"listen"}"#);
        let text = d.run_turn(&load, &SyntheticModel).unwrap().text;
        (
            text.contains("the skill's own words"),
            d.extensions().plugin_diagnostics.join("\n"),
        )
    };
    let fine = (true, String::new());
    let (works, why) = turn();
    assert!(!works && why.contains("tree digest mismatch"), "{why}");

    // The pin is corrected; the wrong digest was just as long.
    lock(&digest);
    assert_eq!(turn(), fine);

    // A half-saved lockfile is told of, and switches nothing off.
    write(&root, "plugins.lock.json", "{");
    let (works, why) = turn();
    assert!(works && why.contains("plugins.lock.json"), "{why}");
    lock(&digest);
    assert_eq!(turn(), fine);

    // An empty folder breaks the plugin and leaves its digest as it was.
    std::fs::create_dir_all(plugin.join("skills/empty")).unwrap();
    lock(&"2".repeat(64));
    turn();
    lock(&digest);
    assert!(!turn().0);
    std::fs::remove_dir(plugin.join("skills/empty")).unwrap();
    assert_eq!(turn(), fine);

    // A plugin that loaded stays when a file in its folder changes under it.
    write(&plugin, "note.txt", "left by a hook");
    assert_eq!(turn(), fine);
    // A half-saved lockfile doesn't switch it off either.
    write(&root, "plugins.lock.json", "{");
    let (works, why) = turn();
    assert!(works && !why.contains("fake-1"), "{why}");
    // Once the pins are read again it doesn't match, and putting the folder right is enough, even
    // beside an edit to agent.json that can't be used.
    lock(&"2".repeat(64));
    assert!(!turn().0);
    lock(&digest);
    let (works, why) = turn();
    assert!(!works && why.contains("tree digest mismatch"), "{why}");
    std::fs::remove_file(plugin.join("note.txt")).unwrap();
    write(&root, "agent.json", "{");
    assert_eq!(turn(), fine);
    assert!(events(&d).contains(&BUNDLE_RELOAD_REJECTED.to_string()));

    // Taken out of the lockfile, it goes.
    write(&root, "plugins.lock.json", r#"{"version":1,"plugins":{}}"#);
    assert_eq!(turn(), (false, String::new()));
}

#[test]
fn a_lane_model_edit_applies_from_the_next_turn_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Daemon::open(&root).unwrap();
    d.capture_test_telemetry();
    let model = Capturing::default();
    d.run_turn(&TurnRequest::new("s", "hello"), &model).unwrap();

    let mut edited = agent_json();
    edited["humanFacing"]["model"] = json!("synthetic-2");
    edited["phrases"] = json!({"tool": ["right away"]});
    write(&root, "agent.json", &edited.to_string());
    d.run_turn(&TurnRequest::new("s", "hello again"), &model)
        .unwrap();
    // Same provider, so the executor the turn was handed serves the new model.
    let last = model.seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last.model, "synthetic-2");
    assert_eq!(d.bundle().agent.phrases["tool"], vec!["right away"]);
    let reloaded: Vec<_> = d
        .telemetry()
        .into_iter()
        .filter(|e| e.name == "lanes_reloaded")
        .collect();
    assert_eq!(reloaded.len(), 1);
    assert_eq!(reloaded[0].attrs["outward"], "synthetic/synthetic-2");
    let doctor = d.doctor();
    let codes: Vec<&str> = doctor["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["code"].as_str())
        .collect();
    assert!(!codes.iter().any(|c| c.contains("restart")), "{codes:?}");
}

#[test]
fn a_lane_provider_edit_runs_the_next_turn_on_the_new_provider() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("switch.ouro");
    let mut agent = agent_json();
    agent["humanFacing"] = json!({"provider": "anthropic", "model": "claude-x"});
    write(&root, "agent.json", &agent.to_string());
    write(&root, "psyche/SOUL.md", "I keep promises.");
    let d = Daemon::open(&root).unwrap();
    let handed = Capturing::default();
    d.run_turn(&TurnRequest::new("s", "hello"), &handed)
        .unwrap();
    assert_eq!(handed.calls(), 1);

    agent["humanFacing"] = json!({"provider": "synthetic", "model": "synthetic-1"});
    write(&root, "agent.json", &agent.to_string());
    let r = d
        .run_turn(&TurnRequest::new("s", "on the new lane"), &handed)
        .unwrap();
    // The handed executor serves the old provider; the turn ran on one built for the new one.
    assert_eq!(handed.calls(), 1);
    assert!(r.text.contains("on the new lane"), "{}", r.text);
}

#[test]
fn a_habits_result_hides_its_links_key_and_says_where_it_is_whole() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    // Made up: it opens nothing.
    let link = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    for (id, trust, body) in [
        ("plan", "family", link),
        ("tidy", "family", "Tidy up."),
        ("open", "acquaintance", link),
    ] {
        let habit = format!("---\ncadence: 1h\nstatus: active\ntrust: {trust}\n---\n{body}\n");
        write(&root, &format!("habits/{id}.md"), &habit);
    }
    let d = Daemon::open(&root).unwrap();
    let read_as = |trust: Trust, tool: &str, id: &str| -> serde_json::Value {
        let mut req = TurnRequest::new("s", &format!(r#"/tool {tool} {{"id":"{id}"}}"#));
        req.trust = trust;
        d.run_turn_arc(&req, Arc::new(SyntheticModel)).unwrap();
        let (text, is_error) = crate::scheduler::last_tool_result_for_session(&root, "s");
        assert!(!is_error, "{text}");
        serde_json::from_str(&text).unwrap()
    };
    let read = |tool: &str, id: &str| read_as(Trust::Family, tool, id);
    let ran = read("run_habit_now", "plan");
    for said in [&ran["summary"], &ran["receipt"]["summary"]] {
        let said = said.as_str().unwrap();
        let hidden = said.contains("plans.example/s/[REDACTED:link-key]");
        assert!(hidden && !said.contains(link), "{ran}");
    }
    let how = ran["hidden"].as_str().unwrap();
    assert!(how.contains("list_scheduled_tasks"), "{how}");
    let whole = read("list_scheduled_tasks", "plan");
    let receipt = &whole["habits"][0]["last_receipt"]["summary"];
    assert!(receipt.as_str().unwrap().contains(link), "{whole}");
    assert!(read("run_habit_now", "tidy")["hidden"].is_null());
    // A guest can't list habits, so it isn't sent to look there.
    let ran = read_as(Trust::Friend, "run_habit_now", "open");
    let how = ran["hidden"].as_str().unwrap();
    assert!(
        how.contains("Only a Family turn") && !how.contains("list_"),
        "{how}"
    );
}

#[test]
fn a_new_credential_leaves_a_daemon_that_reads_none_on_its_own_model() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let mut agent = agent_json();
    agent["humanFacing"] = json!({"provider": "anthropic", "model": "claude-x"});
    write(&root, "agent.json", &agent.to_string());
    let d = Daemon::open(&root).unwrap();
    let handed = Capturing::default();
    assert!(d.reload_credential("anthropic").is_empty());
    d.run_turn(&TurnRequest::new("s", "hello"), &handed)
        .unwrap();
    assert_eq!(handed.calls(), 1);

    // Its other lane, on another provider, reads the stored credential.
    agent["agentFacing"] = json!({"provider": "github-copilot", "model": "claude-x"});
    write(&root, "agent.json", &agent.to_string());
    let d = Daemon::open(&root).unwrap();
    d.set_model(Arc::new(Capturing::default()));
    assert_eq!(d.reload_credential("github-copilot"), ["inner"]);
    assert!(d.reload_credential("anthropic").is_empty());
}

/// Holds its first request until the test lets it go, so a lane edit can land mid-turn.
struct Gated {
    reached: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    seen: Capturing,
}

impl ModelExecutor for Gated {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        if let Some(reached) = self.reached.lock().unwrap().take() {
            reached.send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
        }
        self.seen.complete(r, c)
    }
}

#[test]
fn a_turn_running_when_its_lane_changes_finishes_on_the_model_it_started_with() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let d = Arc::new(Daemon::open(&root).unwrap());
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let gated = Arc::new(Gated {
        reached: Mutex::new(Some(reached_tx)),
        release: Mutex::new(release_rx),
        seen: Capturing::default(),
    });
    let running = {
        let (d, gated) = (Arc::clone(&d), Arc::clone(&gated));
        std::thread::spawn(move || {
            let load = r#"/tool load_skill {"name":"expenses"}"#;
            d.run_turn(&TurnRequest::new("a", load), gated.as_ref())
                .unwrap()
        })
    };
    reached_rx.recv().unwrap();

    let mut edited = agent_json();
    edited["humanFacing"]["model"] = json!("synthetic-two");
    write(&root, "agent.json", &edited.to_string());
    let next = Capturing::default();
    d.run_turn(&TurnRequest::new("b", "hello"), &next).unwrap();
    assert_eq!(next.seen.lock().unwrap()[0].model, "synthetic-two");

    release_tx.send(()).unwrap();
    running.join().unwrap();
    let models: Vec<String> = gated
        .seen
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.model.clone())
        .collect();
    assert!(models.len() >= 2, "{models:?}");
    assert!(models.iter().all(|m| m == "synthetic-1"), "{models:?}");
}

/// What a turn on a model that somebody's API key pays for is told.
const WHO_PAYS: &str = "Your model is billed by use";

#[test]
fn a_habit_started_by_hand_is_told_who_pays() {
    for (provider, billed) in [("anthropic", true), ("github-copilot", false)] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let lane = json!({"provider": provider, "model": "claude-x"});
        let mut agent = agent_json();
        agent["humanFacing"] = lane.clone();
        agent["agentFacing"] = lane;
        write(&root, "agent.json", &agent.to_string());
        let habit = "---\ntitle: File\ncadence: 1h\nstatus: active\n---\nFile expenses.\n";
        write(&root, "habits/file.md", habit);
        let d = Daemon::open(&root).unwrap();
        let model = Arc::new(Capturing::default());
        let mut req = TurnRequest::new("s", r#"/tool run_habit_now {"id":"file"}"#);
        req.trust = Trust::Family;
        let turn = d.run_turn_unjournaled_arc(&req, model.clone(), CancelToken::new());
        let said = turn.unwrap().text;
        assert!(said.contains("completed"), "{said}");
        let seen = model.seen.lock().unwrap();
        let of_habit = |m: &&Message| m.text().contains("File expenses.");
        let asked = (seen.iter()).find_map(|r| r.messages.iter().find(of_habit));
        let told = asked.and_then(turn_context_of).expect("the habit ran");
        assert_eq!(told.contains(WHO_PAYS), billed, "{provider}: {told}");
    }
}

/// The turn has its model before it waits for its chat, so that model's provider decides who pays.
#[test]
fn the_billing_line_follows_the_pinned_model() {
    let billed = json!({"provider": "anthropic", "model": "claude-x"});
    let free = json!({"provider": "synthetic", "model": "synthetic-1"});
    for (before, after, pays) in [(&billed, &free, true), (&free, &billed, false)] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let mut agent = agent_json();
        agent["humanFacing"] = before.clone();
        write(&root, "agent.json", &agent.to_string());
        let d = Daemon::open(&root).unwrap();
        let model = Capturing::default();
        let cancel = CancelToken::new();
        let chat = d.session_lock("s");
        let busy = chat.lock().unwrap();
        std::thread::scope(|threads| {
            let waits = threads.spawn(|| {
                let req = TurnRequest::new("s", "hello");
                d.run_turn_unjournaled(&req, &model, cancel.clone())
            });
            crate::patience::until("the turn to wait for its chat", || {
                cancel.alive_inside() == Alive::WaitingFor("the chat's other turn")
            });
            agent["humanFacing"] = after.clone();
            write(&root, "agent.json", &agent.to_string());
            // Another chat's turn reads the edit.
            let mut other = TurnRequest::new("other", "hello");
            other.lane = LaneName::Inner;
            d.run_turn(&other, &SyntheticModel).unwrap();
            let lane = d.bundle().agent.lane(LaneName::Outward).clone();
            assert_eq!(lane.provider.as_deref(), after["provider"].as_str());
            drop(busy);
            waits.join().unwrap().unwrap();
        });
        let seen = model.seen.lock().unwrap();
        assert_eq!(seen[0].model, before["model"].as_str().unwrap());
        let told = seen[0].messages.last().and_then(turn_context_of).unwrap();
        assert_eq!(told.contains(WHO_PAYS), pays, "{told}");
    }
}

/// Nobody else says that a friend has become a stranger, and the agent has to keep answering.
#[test]
fn a_friend_file_nobody_can_read_is_reported_and_stops_no_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let merged = include_str!("../../ouro-core/tests/fixtures/merged-friend.jsonl");
    write(&root, "friends/pat.json", merged);
    let conflict = format!("<<<<<<< ours\n{merged}>>>>>>> theirs\n");
    write(&root, "friends/sam.json", &conflict);
    let d = Daemon::open(&root).unwrap();
    let r = d
        .run_turn(&TurnRequest::new("s", "hello"), &SyntheticModel)
        .unwrap();
    assert!(r.text.contains("hello"), "{}", r.text);
    let doctor = d.doctor();
    let found = doctor["diagnostics"].as_array().unwrap();
    let named: Vec<_> = (found.iter())
        .filter(|x| x["code"] == "friend_file_unusable")
        .collect();
    assert_eq!(named.len(), 1, "{found:?}");
    assert_eq!(named[0]["severity"], "error");
    let says = named[0]["message"].as_str().unwrap();
    assert!(
        says.contains("friends/sam.json") && says.contains("git conflict"),
        "{says}"
    );
}

/// Both files read well, so nothing else says that a message from that number has two senders.
#[test]
fn doctor_names_friend_files_that_claim_one_sender() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let friend = |name: &str, ids: &str| {
        let trust = if name == "noa" { "stranger" } else { "friend" };
        format!(r#"{{"id":"{name}","name":"{name}","trustLevel":"{trust}","externalIds":[{ids}]}}"#)
    };
    let phone = |provider: &str, number: &str| {
        format!(r#"{{"provider":"{provider}","externalId":"{number}"}}"#)
    };
    let in_tenant = |t: &str| {
        format!(
            r#"{{"provider":"aad","externalId":"0f8fad5b-d9cb-469f-a165-70867728950e","tenantId":"{t}"}}"#
        )
    };
    for (file, ids) in [
        ("max", phone("imessage-handle", "+1 (555) 010-0004")),
        ("noa", phone("imessage", "+15550100004")),
        ("kim", phone("telegram", "15550100004")),
        ("lee", in_tenant("tenant-a")),
        ("sam", in_tenant("tenant-b")),
        // The same access, so it changes nobody's: people share phones.
        ("pat", phone("phone", "+15550100005")),
        ("rob", phone("imessage", "+15550100005")),
    ] {
        write(&root, &format!("friends/{file}.json"), &friend(file, &ids));
    }
    let doctor = Daemon::open(&root).unwrap().doctor();
    let found = doctor["diagnostics"].as_array().unwrap();
    let named: Vec<_> = (found.iter())
        .filter(|x| x["code"] == "friends_share_a_sender")
        .collect();
    assert_eq!(named.len(), 2, "{found:?}");
    // The lower access already applies, and an error would have an update put back.
    let severity = [&named[0]["severity"], &named[1]["severity"]];
    assert_eq!(severity, ["warning", "warning"], "{found:?}");
    let calls = named[1]["message"].as_str().unwrap();
    assert!(calls.contains("the same voice id"), "{calls}");
    let says = named[0]["message"].as_str().unwrap();
    assert!(
        says.contains("friends/max.json") && says.contains("friends/noa.json"),
        "{says}"
    );
    assert!(!says.contains("0004"), "{says}");
}

/// friends' `upsert_group` puts a group chat's own id on everyone in it, as if it were theirs.
#[test]
fn doctor_says_nothing_of_friends_who_are_in_one_group_chat() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let groups = [
        ("imessage-handle", "group:any;+;g1"),
        ("imessage-handle", "imessage:any;+;chat123456789"),
        ("imessage-handle", "book club"),
        ("aad", "group:team-chat"),
        ("aad", "19:abc123@thread.v2"),
        ("aad", "teams:19:meeting_abc@thread.v2"),
        ("telegram-user", "-1001234567890"),
        ("email-address", "group:book-club@example.com"),
        ("a2a-agent", "group:any;+;g1"),
        ("local", "group:family"),
    ];
    for (name, trust) in [
        ("ana", "family"),
        ("ben", "acquaintance"),
        ("cy", "stranger"),
    ] {
        let ids: Vec<serde_json::Value> = (groups.iter())
            .map(|(provider, id)| json!({"provider": provider, "externalId": id}))
            .collect();
        let file = json!({"id": name, "name": name, "trustLevel": trust, "externalIds": ids});
        write(&root, &format!("friends/{name}.json"), &file.to_string());
    }
    let doctor = Daemon::open(&root).unwrap().doctor();
    let found = doctor["diagnostics"].as_array().unwrap();
    let shared = found.iter().any(|x| x["code"] == "friends_share_a_sender");
    assert!(!shared, "{found:?}");
}
