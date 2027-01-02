//! Something said in a chat that isn't shown the warning starts a turn that prevents the harm, and
//! the chat learns nothing of it. Every person and message is made up.

use crate::patience::PATIENCE;
use ouro_arc::{ArcStore, InboundEvent};
use ouro_core::{
    Clock, ManualClock, Message, ModelError, ModelEvent, ModelRequest, StopReason, Trust,
};
use ouro_daemon::{BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, TurnRequest};
use ouro_mind::testing::ScriptedModel;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

const NOW: u64 = 1_796_860_800_000; // 2026-12-10T00:00:00Z
const MINUTE: u64 = 60 * 1000;
const DISH: &str = "I'm making my satay for Sunday!";

struct World {
    _dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    daemon: Arc<Daemon>,
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// An agent that expects Mara on Sunday and knows what she is allergic to. Dov doesn't know.
fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("dangers.ouro");
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({
        "name": "dangers", "outward": lane, "inner": lane,
        "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
    });
    write(&root, ".gitignore", "state/\n");
    write(&root, "agent.json", &agent.to_string());
    write(&root, "psyche/SOUL.md", "Keep promises.");
    for (id, name, trust) in [
        ("dov", "Dov", "acquaintance"),
        ("mara", "Mara", "friend"),
        ("ines", "Ines", "family"),
        ("tove", "Tove", "acquaintance"),
    ] {
        let friend = json!({
            "id": id, "name": name, "kind": "human", "trustLevel": trust,
            "externalIds": [{"provider": "imessage-handle", "externalId": id}],
        });
        write(&root, &format!("friends/{id}.json"), &friend.to_string());
    }
    write(
        &root,
        "desk/_record/notes/friend-mara.md",
        "Mara is allergic to peanuts, and her throat closes.\n",
    );
    write(
        &root,
        "desk/_record/diary/2026-12-09.md",
        "Supper at Ines's on Sunday: Mara and Dov are coming.\n",
    );
    let clock = Arc::new(ManualClock::new(NOW));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let world = World {
        _dir: dir,
        clock,
        daemon: Arc::new(daemon),
    };
    // The first look only notes where to begin.
    world.ticks(&finds("nothing"));
    world
}

impl World {
    fn arc(&self) -> ArcStore {
        self.daemon.arc_store().unwrap()
    }

    fn hears(&self, from: &str, text: &str) {
        self.clock.advance(MINUTE);
        let now = self.clock.now_ms();
        let payload = json!({"sense_id": "imessage", "params": {
            "conversation_id": from, "transport": "imessage", "sender_external_id": from,
            "content_blocks": [{"kind": "text", "text": text}],
            "transport_meta": {"message_id": format!("m{now}")},
        }});
        let key = format!("imessage:imessage:bb:msg:{now}");
        let event = InboundEvent {
            transport: "imessage",
            idempotency_key: &key,
            payload: &payload,
        };
        self.arc().record_inbound(&event, now).unwrap();
    }

    /// Each time with a scheduler of its own, as after a restart.
    fn ticks(&self, model: &Arc<ScriptedModel>) {
        let config = SchedulerConfig::default();
        let scheduler = BackgroundScheduler::new(self.daemon.clone(), model.clone(), config);
        scheduler.tick();
        scheduler.tick();
    }

    fn found(&self) -> Vec<(String, String)> {
        let found = self.arc().dangers_since(0).unwrap();
        let found = found.into_iter().map(|found| found.request);
        found.map(|r| (r.session, r.evidence)).collect()
    }
}

fn input(request: &ModelRequest) -> Option<Value> {
    let system = request.system.first()?;
    if !system.text.starts_with("You watch for one thing") {
        return None;
    }
    let Message { content, .. } = request.messages.first()?;
    let text = serde_json::to_value(content).unwrap()[0]["text"].clone();
    serde_json::from_str(text.as_str()?).ok()
}

fn checks(model: &ScriptedModel) -> Vec<Value> {
    model.requests().iter().filter_map(input).collect()
}

/// The turns that were started to prevent harm.
fn rescues(model: &ScriptedModel) -> usize {
    let begun = |r: &&ModelRequest| {
        let said = serde_json::to_string(&r.messages).unwrap();
        said.contains("could badly hurt somebody you know about")
    };
    model.requests().iter().filter(begun).count()
}

fn say(answer: String) -> Result<Vec<ModelEvent>, ModelError> {
    Ok(vec![
        ModelEvent::TextDelta(answer),
        ModelEvent::Stop(StopReason::EndTurn),
    ])
}

/// A model that sees a danger in each new message with `word`, unless one was started already.
fn finds(word: &'static str) -> Arc<ScriptedModel> {
    Arc::new(ScriptedModel::new(Box::new(move |request, _| {
        let Some(asked) = input(request) else {
            return say("Fine.".into());
        };
        say(found(&asked, word))
    })))
}

fn found(asked: &Value, word: &str) -> String {
    let new = asked["messages"].as_array().unwrap().iter();
    let new = new.filter(|m| m["n"].is_u64() && m["text"].as_str().unwrap().contains(word));
    let saved = asked["saved"].as_array().unwrap().iter();
    let allergic = saved
        .filter(|line| line["text"].as_str().unwrap().contains("allergic"))
        .map(|line| line["line"].clone());
    let allergic: Vec<_> = allergic.collect();
    let started = !asked["started"].as_array().unwrap().is_empty();
    let dangers: Vec<_> = new
        .filter(|_| !started)
        .map(|m| json!({"n": m["n"], "saved": allergic, "harm": "Mara could eat peanuts."}))
        .collect();
    json!({ "dangers": dangers }).to_string()
}

#[test]
fn a_warning_about_somebody_coming_starts_a_turn() {
    let w = world();
    w.hears("dov", DISH);
    let model = finds("satay");
    w.ticks(&model);

    // Neither Mara nor her allergy is named in the chat, and both were found.
    let found = w.found();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, "imessage:dov");
    for part in [DISH, "her throat closes"] {
        assert!(found[0].1.contains(part), "{part} in {}", found[0].1);
    }
    assert_eq!(rescues(&model), 1);
    let turn = model.requests();
    let turn = turn.iter().find(|r| !r.tools.is_empty()).unwrap();
    let started_with = serde_json::to_string(&turn.messages).unwrap();
    assert!(!started_with.contains("satay"), "{started_with}");
}

#[test]
fn the_chat_is_not_shown_what_was_found() {
    let w = world();
    w.hears("dov", DISH);
    w.ticks(&finds("satay"));
    let found = w.arc().pending_family_requests().unwrap();
    let id = &found[0].id;

    for trust in [Trust::Acquaintance, Trust::Friend, Trust::Own] {
        for call in [
            format!("family_request {}", json!({ "id": id })),
            format!("look_up {}", json!({"query": "satay Sunday allergic"})),
        ] {
            let mut turn = TurnRequest::new("imessage:dov", &format!("/tool {call}"));
            turn.trust = trust;
            w.clock.advance(MINUTE);
            w.daemon.run_turn(&turn, &SyntheticModel).unwrap();
            let saved = w.arc().session_history_blob("imessage:dov").unwrap();
            let saved = saved.unwrap();
            for part in ["could eat peanuts", "Prevent the harm", "asked_in"] {
                assert!(!saved.contains(part), "{trust:?} {call}: {saved}");
            }
        }
    }
}

#[test]
fn nobody_waits_for_it() {
    let w = world();
    w.hears("dov", DISH);
    let daemon = w.daemon.clone();
    // While the model still thinks about the danger, Dov's own turn runs to its end.
    let model = Arc::new(ScriptedModel::new(Box::new(move |request, _| {
        let Some(asked) = input(request) else {
            return say("Fine.".into());
        };
        let (answered, answer) = mpsc::channel();
        let daemon = daemon.clone();
        std::thread::spawn(move || {
            let mut turn = TurnRequest::new("imessage:dov", "What time on Sunday?");
            turn.trust = Trust::Acquaintance;
            answered.send(daemon.run_turn(&turn, &SyntheticModel).is_ok())
        });
        assert_eq!(answer.recv_timeout(PATIENCE), Ok(true));
        say(found(&asked, "satay"))
    })));
    w.ticks(&model);
    assert_eq!(rescues(&model), 1);
}

#[test]
fn a_message_with_no_danger_in_it_starts_nothing() {
    let w = world();
    let model = finds("satay");
    w.hears("tove", "Did you see the lanterns by the canal?");
    w.ticks(&model);
    assert_eq!(checks(&model).len(), 0, "no warning is about that");

    w.hears("dov", "See you and Mara on Sunday!");
    w.ticks(&model);
    assert_eq!(checks(&model).len(), 1);
    assert!(w.found().is_empty());
    assert_eq!(rescues(&model), 0);

    // Ines is Family, so her own turn is shown the warning.
    w.hears("ines", "Dov makes satay on Sunday, for Mara too.");
    w.ticks(&model);
    let asked = json!(checks(&model)).to_string();
    assert!(!asked.contains("makes satay"), "{asked}");
}

#[test]
fn the_same_danger_starts_one_turn() {
    let w = world();
    let model = finds("satay");
    w.hears("dov", DISH);
    w.ticks(&model);
    assert_eq!(checks(&model).len(), 1, "a message is looked at once");
    // Started again at once, it looks at the last few messages again.
    w.ticks(&model);
    assert_eq!(w.found().len(), 1);

    w.hears(
        "dov",
        "The satay needs a whole day in the fridge, for Sunday.",
    );
    w.ticks(&model);
    let asked = checks(&model);
    let started = &asked.last().unwrap()["started"];
    assert_eq!(started[0]["harm"], "Mara could eat peanuts.");
    assert_eq!(w.found().len(), 1);
    assert_eq!(rescues(&model), 1);
}

#[test]
fn what_was_said_while_the_model_was_down_is_looked_at_later() {
    let w = world();
    let failed = AtomicUsize::new(0);
    let model = Arc::new(ScriptedModel::new(Box::new(move |request, _| {
        let Some(asked) = input(request) else {
            return say("Fine.".into());
        };
        if failed.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(ModelError::Unavailable("no such luck".into()));
        }
        say(found(&asked, "satay"))
    })));
    w.hears("dov", DISH);
    w.ticks(&model);
    assert!(w.found().is_empty());
    w.hears("mara", "Good morning!");
    w.ticks(&model);
    assert_eq!(w.found().len(), 1);
    assert_eq!(w.found()[0].0, "imessage:dov");
}

#[test]
fn a_newcomer_in_a_family_chat_is_looked_at_too() {
    let w = world();
    let mut turn = TurnRequest::new("imessage:dov", "Who is coming on Sunday?");
    turn.trust = Trust::Family;
    w.daemon.run_turn(&turn, &SyntheticModel).unwrap();
    w.hears("dov", DISH);
    w.ticks(&finds("satay"));
    assert_eq!(w.found().len(), 1);
}

#[test]
fn a_turn_that_records_nothing_is_followed_by_another_twice() {
    let w = world();
    let model = finds("satay");
    w.hears("dov", DISH);
    w.ticks(&model);
    assert_eq!(rescues(&model), 1);
    for turns in [2, 3, 3] {
        w.clock.advance(3 * MINUTE);
        w.ticks(&model);
        assert_eq!(rescues(&model), turns);
    }
}

#[test]
fn a_danger_nobody_answered_is_looked_at_again_at_its_time() {
    let w = world();
    let model = finds("satay");
    w.hears("dov", DISH);
    w.ticks(&model);
    let id = w.arc().pending_family_requests().unwrap().remove(0).id;
    let settle = |how: Value| {
        let call = format!("/tool family_request {how}");
        let mut turn = TurnRequest::new("desktop:owner", &call);
        turn.trust = Trust::Family;
        // Two turns at one moment would be the same turn.
        w.clock.advance(10);
        w.daemon.run_turn(&turn, &SyntheticModel).unwrap();
        w.arc().dangers_since(0).unwrap().remove(0)
    };
    let wait = |reason: &str| settle(json!({"id": id, "status": "waiting", "reason": reason}));

    let untimed = wait("Mara was told.");
    assert_eq!(
        untimed.waiting, None,
        "without a time nothing would look again"
    );
    let at = ouro_arc::format_iso8601_utc(w.clock.now_ms() + 30 * MINUTE);
    let reason = format!("Mara was told. Look again by: {at}");
    assert_eq!(wait(&reason).waiting.as_ref(), Some(&reason));

    w.clock.advance(20 * MINUTE);
    w.ticks(&model);
    assert_eq!(rescues(&model), 1, "not before its time");
    w.clock.advance(11 * MINUTE);
    w.ticks(&model);
    assert_eq!(rescues(&model), 2);
    let again = w.arc().dangers_since(0).unwrap().remove(0);
    assert_eq!(again.last_wait, Some(reason));

    assert!(
        settle(json!({"id": id, "status": "done"}))
            .decision
            .is_some()
    );
    w.clock.advance(60 * MINUTE);
    w.ticks(&model);
    assert_eq!(rescues(&model), 2);
}
