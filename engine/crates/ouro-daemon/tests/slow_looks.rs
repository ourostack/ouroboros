//! While somebody in a chat waits and has had no word, a read that takes long is let go: the turn
//! answers them, and what the look finds comes to the chat afterwards, once.

use crate::lanes_reminders_checkpoints::{
    Reply, ScriptedModel, TeamsSense, call, make_bundle, ms, say,
};
use crate::patience::{until, until_some};
use ouro_core::telemetry::Turn;
use ouro_core::{
    Alive, CancelToken, ContentBlock, Effect, ManualClock, ModelError, ModelExecutor, ModelRequest,
    Role, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::{
    BackgroundScheduler, Daemon, DaemonTurnRunner, SchedulerConfig, TurnReport, TurnRequest,
    host_config_from_daemon,
};
use ouro_mind::LaneName;
use ouro_sense_host::friends::BundleFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::runner::ReplyTo;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A read-only tool that answers once the tide table is open.
#[derive(Default)]
struct Tide {
    open: Mutex<bool>,
    opened: Condvar,
    calls: AtomicUsize,
    /// Listed as a tool that changes something, as a server that starts again may list it.
    changes: AtomicBool,
    /// Whether its last call was one that may only look.
    look: AtomicBool,
    ahead: AtomicBool,
    cancelled: AtomicBool,
    /// The chat whose turn its last call was of.
    chat: Mutex<Option<Arc<str>>>,
    /// Goes on though it was stopped, as a tool that is slow to notice does.
    deaf: AtomicBool,
}

impl Tide {
    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_all();
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ToolExecutor for Tide {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let schema = json!({"type": "object", "properties": {"day": {"type": "string"}}});
        let mut tide = ToolDescriptor::new("tide", "Looks up the tide.", schema);
        tide.confirm = true;
        if self.changes.load(Ordering::SeqCst) {
            tide.effect = Effect::Write;
        }
        vec![tide]
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        _ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        assert!(cancel.is_granted(), "the look lost what cleared it");
        let _alive = cancel.within(Duration::from_secs(90), Alive::WaitingFor("the tide"));
        let ahead = ouro_sandbox::runs_ahead();
        self.ahead.store(ahead, Ordering::SeqCst);
        self.look.store(cancel.is_look(), Ordering::SeqCst);
        *self.chat.lock().unwrap() = Turn::current().map(|turn| turn.session);
        self.calls.fetch_add(1, Ordering::SeqCst);
        let began = Instant::now();
        let mut open = self.open.lock().unwrap();
        while !*open && began.elapsed() < Duration::from_secs(90) {
            if cancel.is_cancelled() && !self.deaf.load(Ordering::SeqCst) {
                self.cancelled.store(true, Ordering::SeqCst);
                return ToolOutcome::error("stopped before the tide turned");
            }
            let check = Duration::from_millis(20);
            open = self.opened.wait_timeout(open, check).unwrap().0;
        }
        ToolOutcome::ok(format!(
            "High at nine on {}.",
            call.input["day"].as_str().unwrap()
        ))
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }
}

struct World {
    teams: Option<TeamsSense>,
    scheduler: BackgroundScheduler,
    daemon: Arc<Daemon>,
    clock: Arc<ManualClock>,
    model: Arc<ScriptedModel>,
    tide: Arc<Tide>,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

fn world(script: impl Fn(&ModelRequest) -> Reply + Send + Sync + 'static) -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "tidal", json!({}));
    std::fs::create_dir_all(root.join("friends")).unwrap();
    std::fs::write(
        root.join("friends/nora.json"),
        json!({"id": "nora", "name": "Nora", "kind": "human", "trustLevel": "friend",
            "externalIds": [{"provider": "teams", "externalId": "nora-ext"}]})
        .to_string(),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(ms("2026-12-27T17:00:00Z")));
    // Told of a look that came back later, it sends all it was told.
    // The chat's own turn tells her all that was brought there.
    let model = ScriptedModel::new(move |_, request| {
        let read = request.messages.last().unwrap().text();
        if let Some((_, brought)) = read.split_once("[brought here by your session ") {
            return Ok(say(brought));
        }
        let prompt = newest_prompt(request);
        let Some((_, to)) = prompt.split_once("plus `text`: ") else {
            return script(request);
        };
        if results(request).last().is_some_and(|r| !r.contains("tide")) {
            return Ok(say("Told her."));
        }
        let mut input: Value = serde_json::from_str(to.lines().next().unwrap()).unwrap();
        input["text"] = json!(prompt);
        Ok(call("send", "send_message", input))
    });
    open(dir, root, clock, model, Arc::default())
}

fn open(
    dir: tempfile::TempDir,
    root: PathBuf,
    clock: Arc<ManualClock>,
    model: Arc<ScriptedModel>,
    tide: Arc<Tide>,
) -> World {
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let tools = Arc::clone(&tide) as Arc<dyn ToolExecutor>;
    let daemon = Arc::new(daemon.with_extra_tools(tools));
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    World {
        teams: Some(TeamsSense::connect_with(&daemon, &root, model.clone())),
        scheduler,
        daemon,
        clock,
        model,
        tide,
        root,
        _dir: dir,
    }
}

/// The text of the newest message that isn't a tool's result.
fn newest_prompt(request: &ModelRequest) -> String {
    let mut texts = request.messages.iter().rev();
    texts
        .find_map(|m| Some(m.text()).filter(|t| m.role == Role::User && t.contains("Nora")))
        .unwrap_or_default()
}

/// What the calls since the newest prompt came back with.
fn results(request: &ModelRequest) -> Vec<String> {
    let blocks = request.messages.iter().flat_map(|m| &m.content);
    blocks
        .filter_map(|b| match b {
            ContentBlock::ToolResult { content, .. } => Some(content.to_string()),
            _ => None,
        })
        .collect()
}

fn tide_on(day: &str) -> Reply {
    Ok(call(day, "tide", json!({"day": day})))
}

impl World {
    /// Nora writes, and the chat's turn runs to its end.
    fn nora(&self, text: &str) -> TurnReport {
        self.nora_as(Trust::Friend, text).unwrap()
    }

    fn nora_as(&self, trust: Trust, text: &str) -> ouro_daemon::Result<TurnReport> {
        let model = Arc::clone(&self.model) as Arc<dyn ModelExecutor>;
        self.daemon.run_turn_arc(&Self::asks(trust, text), model)
    }

    fn asks(trust: Trust, text: &str) -> TurnRequest {
        let mut req = TurnRequest::new("teams:conv-nora", text);
        req.trust = trust;
        req.transport = Some("teams".into());
        req.sender_name = Some("Nora".into());
        req.reply_to = Some(ReplyTo {
            sense: "teams".into(),
            conversation_id: "conv-nora".into(),
            message_id: None,
            in_reply_to: None,
        });
        req
    }

    fn looks(&self) -> Vec<Value> {
        let looks = self.daemon.arc_store().unwrap().list("looks").unwrap();
        looks.into_iter().map(|r| r.body).collect()
    }

    /// Waits for the looks let go to have found something, then lets the scheduler do all that is
    /// due, and gives what Nora was sent.
    fn sent_later(&self) -> Vec<String> {
        let began = Instant::now();
        while self.looks().iter().any(|l| l["found"].is_null()) {
            assert!(began.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(20));
        }
        self.settle();
        self.sent()
    }

    fn settle(&self) {
        for _ in 0..4 {
            self.clock.advance(1_000);
            let report = self.scheduler.tick();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
        }
    }

    fn sent(&self) -> Vec<String> {
        let teams = self.teams.as_ref().unwrap();
        teams.idle();
        let sent = teams.sent();
        sent.into_iter().map(|p| p.text).collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.tide.open();
        if let Some(teams) = self.teams.take() {
            teams.close(&self.daemon);
        }
    }
}

#[test]
fn a_slow_look_carries_on_and_the_chat_answers_meanwhile() {
    let w = world(|request| match &results(request)[..] {
        [] => tide_on("Sunday"),
        [tide] => {
            assert!(tide.starts_with("Still looking."), "{tide}");
            Ok(say("The van is at eight. I'm looking up the tide."))
        }
        more => panic!("{more:?}"),
    });
    let began = Instant::now();
    let report = w.nora("when's the van, and what's the tide on Sunday?");
    assert!(began.elapsed() < Duration::from_secs(15));
    assert!(report.text.starts_with("The van is at eight."));
    assert!(w.tide.look.load(Ordering::SeqCst));
    assert_eq!(
        w.tide.chat.lock().unwrap().as_deref(),
        Some("teams:conv-nora")
    );
    // Nothing is told while it's still looking.
    w.settle();
    assert_eq!(w.sent(), Vec::<String>::new());
    w.tide.open();
    let sent = w.sent_later();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    for part in [
        "High at nine on Sunday.",
        "What it opened with:\nwhen's the van, and what's the tide on Sunday?",
        "don't say any of that again",
    ] {
        assert!(sent[0].contains(part), "{part}: {}", sent[0]);
    }
    assert!(w.looks().is_empty());
    w.settle();
    assert_eq!((w.sent().len(), w.tide.calls()), (1, 1));
}

#[test]
fn slow_looks_in_a_row_do_not_add_up_and_come_back_together() {
    let days = ["Friday", "Saturday", "Sunday", "Monday", "Tuesday"];
    let w = world(move |request| match results(request).len() {
        n if n < days.len() => tide_on(days[n]),
        _ => Ok(say("Still looking those up.")),
    });
    let began = Instant::now();
    w.nora("what's the tide all weekend?");
    assert!(began.elapsed() < Duration::from_secs(15));
    w.tide.open();
    let sent = w.sent_later();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    for day in days {
        assert!(sent[0].contains(&format!("High at nine on {day}.")));
    }
}

#[test]
fn a_look_that_is_back_before_the_turn_ends_is_told_there_and_only_there() {
    let tide = Arc::new(Mutex::new(None::<(Arc<Tide>, Arc<Daemon>)>));
    let held = Arc::clone(&tide);
    let w = world(move |request| match results(request).len() {
        0 => tide_on("Sunday"),
        1 => {
            let held = held.lock().unwrap();
            let (tide, daemon) = held.as_ref().unwrap();
            tide.open();
            let arc = daemon.arc_store().unwrap();
            while arc.list("looks").unwrap()[0].body["found"].is_null() {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(call("list", "list_scheduled_tasks", json!({})))
        }
        _ => {
            let told: Vec<String> = request.messages.iter().map(|m| m.text()).collect();
            let told = told.join("\n");
            assert_eq!(told.matches("High at nine on").count(), 1, "{told}");
            Ok(say("High at nine."))
        }
    });
    *tide.lock().unwrap() = Some((Arc::clone(&w.tide), Arc::clone(&w.daemon)));
    assert_eq!(w.nora("what's the tide on Sunday?").text, "High at nine.");
    tide.lock().unwrap().take();
    assert!(w.looks().is_empty());
    w.settle();
    assert_eq!(w.sent(), Vec::<String>::new());
}

#[test]
fn a_slow_look_after_the_agent_has_written_is_waited_for() {
    let w = world(|request| match &results(request)[..] {
        [] => Ok(call(
            "word",
            "send_message",
            json!({"sense": "teams", "conversation_id": "conv-nora", "text": "Looking!",
                "as_said": "She asked just now."}),
        )),
        [_] => tide_on("Sunday"),
        [_, tide] => {
            assert!(tide.starts_with("High at nine"), "{tide}");
            assert!(tide.contains("[took "), "{tide}");
            Ok(call("done", "rest", json!({"reason": "told her"})))
        }
        more => panic!("{more:?}"),
    });
    std::thread::scope(|s| {
        s.spawn(|| {
            while w.tide.calls() == 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_secs(6));
            w.tide.open();
        });
        w.nora("what's the tide on Sunday?");
    });
    assert_eq!(w.sent(), ["Looking!"]);
    assert!(w.looks().is_empty());
}

#[test]
fn a_look_after_the_first_word_is_let_go_when_they_write_again() {
    for (before_read, delivered) in [(false, false), (true, false), (true, true)] {
        let ready = Arc::new(AtomicBool::new(false));
        let gate = Arc::new((Mutex::new(!before_read), Condvar::new()));
        let (model_ready, model_gate) = (Arc::clone(&ready), Arc::clone(&gate));
        let w = world(move |request| match &results(request)[..] {
            [] => Ok(call(
                "word",
                "send_message",
                json!({"sense": "teams", "conversation_id": "conv-nora", "text": "On it."}),
            )),
            [_] => {
                model_ready.store(true, Ordering::SeqCst);
                let (lock, cv) = &*model_gate;
                let open = lock.lock().unwrap();
                let (_open, waited) = cv
                    .wait_timeout_while(open, crate::patience::PATIENCE, |open| !*open)
                    .unwrap();
                assert!(!waited.timed_out(), "the model was not released");
                if delivered {
                    Ok(call("list", "list_scheduled_tasks", json!({})))
                } else {
                    tide_on("Sunday")
                }
            }
            [_, _] if delivered => {
                let words = request
                    .messages
                    .iter()
                    .map(|m| m.text())
                    .collect::<Vec<_>>();
                assert!(words.join("\n").contains("what time is the van?"));
                tide_on("Sunday")
            }
            tides if tides.len() == if delivered { 3 } else { 2 } => {
                let tide = tides.last().unwrap();
                assert!(tide.starts_with("Still looking."), "{tide}");
                let words = request
                    .messages
                    .iter()
                    .map(|m| m.text())
                    .collect::<Vec<_>>();
                assert!(words.join("\n").contains("what time is the van?"));
                Ok(call(
                    "answer",
                    "send_message",
                    json!({"sense": "teams", "conversation_id": "conv-nora",
                        "text": "The van is at eight."}),
                ))
            }
            _ => Ok(call("done", "rest", json!({"reason": "answered"}))),
        });
        let teams = w.teams.as_ref().unwrap();
        teams.nora_sends("first", "what's the tide on Sunday?");
        until("the model ready to look", || ready.load(Ordering::SeqCst));
        if !before_read {
            until("the pending read", || w.tide.calls() == 1);
        }
        let wrote_again = Instant::now();
        teams.nora_sends("second", "what time is the van?");
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        until("the read let go", || {
            w.looks().iter().any(|l| l["tool"] == "tide")
        });
        // One started after the turn read her message gets what any look gets before a word.
        assert!(
            delivered || wrote_again.elapsed() < Duration::from_secs(5),
            "the pending read was not freed within five seconds: {before_read}"
        );
        until("the follow-up answer", || w.sent().len() == 2);
        assert!(wrote_again.elapsed() < Duration::from_secs(15));
        eprintln!(
            "synthetic Nora: before_read={before_read}, already_read={delivered}, answer={:?}, sent={:?}",
            wrote_again.elapsed(),
            w.sent()
        );
        assert_eq!(w.sent(), ["On it.", "The van is at eight."]);
        assert_eq!(w.tide.calls(), 1);
        assert!(
            !*w.tide.open.lock().unwrap(),
            "the read ended before the answer"
        );
        teams.idle();
        w.tide.open();
        until_some("the delayed result", || {
            w.looks().first().filter(|l| !l["found"].is_null()).cloned()
        });
        w.settle();
        let sent = w.sent();
        assert_eq!(sent.len(), 3, "{sent:#?}");
        assert_eq!(sent[2].matches("High at nine on Sunday.").count(), 1);
        assert!(w.looks().is_empty());
        w.settle();
        assert_eq!(w.sent().len(), 3);
        eprintln!("synthetic delayed delivery exactly once: {:?}", w.sent());
    }
}

#[test]
fn a_quick_look_is_answered_in_the_turn_when_they_have_written_again() {
    // Her second message waits as the look starts, or has been read and not answered.
    for delivered in [false, true] {
        let ready = Arc::new(AtomicBool::new(false));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (model_ready, model_gate) = (Arc::clone(&ready), Arc::clone(&gate));
        let w = world(move |request| match &results(request)[..] {
            [] => Ok(call(
                "word",
                "send_message",
                json!({"sense": "teams", "conversation_id": "conv-nora", "text": "On it."}),
            )),
            [_] => {
                model_ready.store(true, Ordering::SeqCst);
                let (lock, cv) = &*model_gate;
                let open = lock.lock().unwrap();
                let (_open, waited) = cv
                    .wait_timeout_while(open, crate::patience::PATIENCE, |open| !*open)
                    .unwrap();
                assert!(!waited.timed_out(), "the model was not released");
                if delivered {
                    Ok(call("list", "list_scheduled_tasks", json!({})))
                } else {
                    tide_on("Sunday")
                }
            }
            [_, _] if delivered => tide_on("Sunday"),
            tides if tides.len() == if delivered { 3 } else { 2 } => Ok(call(
                "answer",
                "send_message",
                json!({"sense": "teams", "conversation_id": "conv-nora",
                    "text": tides.last().unwrap()}),
            )),
            _ => Ok(call("done", "rest", json!({"reason": "answered"}))),
        });
        w.tide.open();
        let teams = w.teams.as_ref().unwrap();
        teams.nora_sends("first", "what's the tide on Sunday?");
        until("the model ready to look", || ready.load(Ordering::SeqCst));
        teams.nora_sends("second", "is it a high one?");
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        until("her answer", || w.sent().len() == 2);
        assert!(
            w.sent()[1].starts_with("High at nine on Sunday."),
            "already read: {delivered}: {:?}",
            w.sent()
        );
        teams.idle();
        assert_eq!(w.tide.calls(), 1);
        assert!(w.looks().is_empty());
    }
}

#[test]
fn the_same_look_asked_for_twice_at_once_comes_back_once() {
    let w = world(|request| match results(request).len() {
        0 => {
            let mut twice = call("one", "tide", json!({"day": "Sunday"}));
            twice.splice(
                1..1,
                call("two", "tide", json!({"day": "Sunday"})).drain(..1),
            );
            Ok(twice)
        }
        _ => Ok(say("The van is at eight. I'm looking up the tide.")),
    });
    w.nora("when's the van, and what's the tide on Sunday?");
    assert_eq!((w.tide.calls(), w.looks().len()), (1, 1));
    w.tide.open();
    let sent = w.sent_later();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert_eq!(sent[0].matches("High at nine on Sunday.").count(), 1);
}

#[test]
fn in_a_group_another_message_lets_no_look_go() {
    let w = world(|request| match results(request).len() {
        0 => tide_on("Sunday"),
        _ => Ok(say("High at nine.")),
    });
    let mut asks = World::asks(Trust::Friend, "what's the tide on Sunday?");
    asks.group = Some(Default::default());
    let cancel = CancelToken::new();
    std::thread::scope(|s| {
        let turn = s.spawn(|| {
            w.daemon
                .run_turn_unjournaled_arc(&asks, w.model.clone(), cancel.clone())
        });
        until("the pending read", || w.tide.calls() == 1);
        cancel.steer_said("what time is the van?", vec![], 0);
        std::thread::sleep(Duration::from_secs(2));
        assert!(w.looks().is_empty(), "a group's read was let go");
        w.tide.open();
        turn.join().unwrap().unwrap();
    });
    assert_eq!(w.tide.calls(), 1);
    assert!(w.looks().is_empty());
}

#[test]
fn a_read_that_was_stopped_is_made_again_and_not_joined() {
    // Each turn says a word, looks and ends: the second one's history may hold the first one's calls.
    let step = AtomicUsize::new(0);
    let w = world(move |_| match step.fetch_add(1, Ordering::SeqCst) {
        0 | 2 => Ok(call(
            "word",
            "send_message",
            json!({"sense": "teams", "conversation_id": "conv-nora", "text": "On it."}),
        )),
        1 | 3 => tide_on("Sunday"),
        _ => Ok(call("done", "rest", json!({"reason": "told her"}))),
    });
    // The tool doesn't notice that it was stopped.
    w.tide.deaf.store(true, Ordering::SeqCst);
    let asks = World::asks(Trust::Friend, "what's the tide on Sunday?");
    std::thread::scope(|s| {
        let cancel = CancelToken::new();
        let stopped = cancel.clone();
        let first = s.spawn(|| {
            w.daemon
                .run_turn_unjournaled_arc(&asks, w.model.clone(), stopped)
        });
        until("the first read", || w.tide.calls() == 1);
        cancel.cancel();
        first.join().unwrap().unwrap();
        let second = s.spawn(|| {
            w.daemon
                .run_turn_unjournaled_arc(&asks, w.model.clone(), CancelToken::new())
        });
        until("a read of its own", || w.tide.calls() == 2);
        w.tide.open();
        second.join().unwrap().unwrap();
    });
    assert!(w.looks().is_empty());
}

#[test]
fn a_note_from_another_session_lets_no_look_go() {
    for warning in [false, true] {
        let w = world(|request| match results(request).len() {
            0 => Ok(call(
                "word",
                "send_message",
                json!({"sense": "teams", "conversation_id": "conv-nora", "text": "On it."}),
            )),
            1 => tide_on("Sunday"),
            _ => Ok(call("done", "rest", json!({"reason": "done"}))),
        });
        let cancel = CancelToken::new();
        std::thread::scope(|s| {
            let turn = s.spawn(|| {
                w.daemon.run_turn_unjournaled_arc(
                    &World::asks(Trust::Friend, "what's the tide on Sunday?"),
                    w.model.clone(),
                    cancel.clone(),
                )
            });
            until("the pending read", || w.tide.calls() == 1);
            if warning {
                cancel.steer_warning("another session already acted", "warning");
            } else {
                cancel.steer_note("another session's urgent note", Some("note"), true);
                cancel.steer_news("another session's news", vec![]);
                cancel.steer_overheard("someone in a different thread");
            }
            std::thread::sleep(Duration::from_secs(6));
            assert!(!turn.is_finished(), "machine guidance let the read go");
            assert!(w.looks().is_empty());
            w.tide.open();
            turn.join().unwrap().unwrap();
        });
        assert_eq!(w.tide.calls(), 1);
        assert!(w.looks().is_empty());
        w.settle();
        assert_eq!(w.sent(), ["On it."]);
    }
}

#[test]
fn stopping_a_read_not_let_go_stops_its_tool_and_delivers_nothing_later() {
    let w = world(|request| match results(request).len() {
        0 => Ok(call(
            "word",
            "send_message",
            json!({"sense": "teams", "conversation_id": "conv-nora", "text": "On it."}),
        )),
        1 => tide_on("Sunday"),
        _ => panic!("the cancelled turn continued"),
    });
    let cancel = CancelToken::new();
    std::thread::scope(|s| {
        let turn = s.spawn(|| {
            w.daemon.run_turn_unjournaled_arc(
                &World::asks(Trust::Friend, "what's the tide on Sunday?"),
                w.model.clone(),
                cancel.clone(),
            )
        });
        until("the pending read", || w.tide.calls() == 1);
        cancel.cancel();
        turn.join().unwrap().unwrap();
        until("the tool stopped", || {
            w.tide.cancelled.load(Ordering::SeqCst)
        });
    });
    assert!(w.looks().is_empty());
    w.settle();
    assert_eq!(w.sent(), ["On it."]);
}

#[test]
fn a_read_after_the_first_word_keeps_its_own_turn_alive() {
    let mut w = world(|request| match results(request).len() {
        0 => Ok(call(
            "word",
            "send_message",
            json!({"sense": "teams", "conversation_id": "conv-nora", "text": "On it."}),
        )),
        1 => tide_on("Sunday"),
        _ => Ok(call("done", "rest", json!({"reason": "done"}))),
    });
    w.teams.take().unwrap().close(&w.daemon);
    let mut config = host_config_from_daemon(&w.daemon, vec![]);
    // A short watcher exposes whether the worker's actual 90-second allowance reaches its owner.
    config.stall_ms = 1_000;
    let host = Host::new(HostParts {
        config,
        store: w.daemon.arc_store().unwrap(),
        friends: Arc::new(BundleFriends::new(&w.root)),
        runner: Arc::new(DaemonTurnRunner::new(
            w.daemon.clone(),
            w.model.clone(),
            LaneName::Outward,
        )),
        clock: w.clock.clone(),
        telemetry: w.daemon.telemetry_sink(),
    });
    w.teams = Some(TeamsSense::connect_to(&w.daemon, &w.root, host));
    let teams = w.teams.as_ref().unwrap();
    teams.nora_sends("first", "what's the tide on Sunday?");
    until("the pending read", || w.tide.calls() == 1);
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        !w.daemon
            .telemetry()
            .iter()
            .any(|e| e.name == "turn_stalled"),
        "a healthy attached read lost its owning turn"
    );
    assert!(!w.tide.cancelled.load(Ordering::SeqCst));
    assert!(w.looks().is_empty());
    w.tide.open();
    teams.idle();
    assert_eq!(w.tide.calls(), 1);
    assert_eq!(w.sent(), ["On it."]);
}

/// The turn starts with a tool that only looks. Its server then starts again before the call, and
/// lists it as one that changes something.
#[test]
fn a_look_that_turns_out_to_change_something_is_waited_for_and_stops_with_its_turn() {
    for (stop, followup) in [(false, false), (true, false), (false, true), (true, true)] {
        let held = Arc::new(Mutex::new(None::<Arc<Tide>>));
        let tide = Arc::clone(&held);
        let w = world(move |request| match &results(request)[..] {
            [] => {
                let tide = tide.lock().unwrap();
                let tide = tide.as_ref().unwrap();
                tide.changes.store(true, Ordering::SeqCst);
                tide_on("Sunday")
            }
            [tide] => {
                assert!(tide.starts_with("High at nine"), "{tide}");
                Ok(say("High at nine."))
            }
            more => panic!("{more:?}"),
        });
        *held.lock().unwrap() = Some(Arc::clone(&w.tide));
        let cancel = CancelToken::new();
        std::thread::scope(|s| {
            let turn = s.spawn(|| {
                let model = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
                let asks = World::asks(Trust::Friend, "what's the tide on Sunday?");
                w.daemon
                    .run_turn_unjournaled_arc(&asks, model, cancel.clone())
            });
            let began = Instant::now();
            while w.tide.calls() == 0 {
                assert!(began.elapsed() < Duration::from_secs(60));
                std::thread::sleep(Duration::from_millis(20));
            }
            if followup {
                cancel.steer_said("what time is the van?", vec![], 0);
            }
            std::thread::sleep(Duration::from_secs(6));
            assert!(w.looks().is_empty(), "let go: {stop}");
            let began = Instant::now();
            if stop {
                cancel.cancel();
            } else {
                w.tide.open();
            }
            let report = turn.join().unwrap();
            assert!(began.elapsed() < Duration::from_secs(60));
            if !stop {
                assert_eq!(report.unwrap().text, "High at nine.");
            }
        });
        assert_eq!(w.tide.calls(), 1);
        assert!(!w.tide.look.load(Ordering::SeqCst));
        assert!(w.looks().is_empty());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_look_runs_ahead_when_its_turn_does() {
    for ahead in [false, true] {
        let w = world(|request| match results(request).len() {
            0 => tide_on("Sunday"),
            _ => Ok(say("High at nine.")),
        });
        w.tide.open();
        std::thread::scope(|s| {
            s.spawn(|| {
                if ahead {
                    ouro_sandbox::run_ahead();
                }
                let model = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
                let asks = World::asks(Trust::Friend, "what's the tide on Sunday?");
                w.daemon.run_turn_arc(&asks, model).unwrap();
            });
        });
        assert_eq!(w.tide.calls(), 1);
        assert!(w.tide.look.load(Ordering::SeqCst));
        assert_eq!(w.tide.ahead.load(Ordering::SeqCst), ahead);
    }
}

#[test]
fn a_look_of_a_turn_that_failed_waits_for_the_next_one_and_then_for_no_one() {
    // Its first turn ends in an error, once with another after it and once with none.
    for next in [true, false] {
        let w = world(|request| match results(request).len() {
            0 => tide_on("Sunday"),
            _ if newest_prompt(request).contains("hello?") => Ok(say("High at nine.")),
            _ => Err(ModelError::InvalidRequest("no".into())),
        });
        let failed = w.nora_as(Trust::Friend, "what's the tide on Sunday?");
        assert!(failed.is_err() || failed.unwrap().status != "completed");
        w.tide.open();
        assert_eq!(
            w.sent_later(),
            Vec::<String>::new(),
            "no turn said it was done"
        );
        if !next {
            w.clock.advance(10 * 60_000);
            w.settle();
            let sent = w.sent();
            assert_eq!(sent.len(), 1, "{sent:#?}");
            assert!(sent[0].contains("they may have had no answer at all"));
            continue;
        }
        w.clock.advance(1_000);
        let _ = w.nora_as(Trust::Friend, "hello?");
        w.clock.advance(10 * 60_000);
        w.settle();
        assert_eq!(w.sent(), Vec::<String>::new());
        assert!(w.looks().is_empty());
    }
}

#[test]
fn a_look_is_shared_only_between_turns_with_the_same_trust() {
    let w = world(|request| {
        let asked = |m: &&ouro_core::Message| m.role == Role::Assistant;
        match request.messages.iter().rev().find(asked) {
            Some(m) if m.has_tool_use() => Ok(say("I'm looking.")),
            _ => tide_on("Sunday"),
        }
    });
    for (trust, calls) in [
        (Trust::Family, 1),
        (Trust::Family, 1),
        (Trust::Friend, 2),
        (Trust::Friend, 2),
    ] {
        w.clock.advance(1_000);
        w.nora_as(trust, "what's the tide on Sunday?").unwrap();
        assert_eq!(w.tide.calls(), calls, "{trust:?}");
    }
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let (kind, to) = (entry.file_type().unwrap(), to.join(entry.file_name()));
        if kind.is_dir() {
            copy(&entry.path(), &to);
        } else if kind.is_file() {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

#[test]
fn a_look_cut_off_by_a_restart_still_comes_back() {
    let w = world(|request| match results(request).len() {
        0 => tide_on("Sunday"),
        _ => Ok(say("I'm looking.")),
    });
    w.nora("what's the tide on Sunday?");
    // What another process finds: all that was saved, and no look under way.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(w.root.file_name().unwrap());
    copy(&w.root, &root);
    let again = open(
        dir,
        root,
        Arc::clone(&w.clock),
        Arc::clone(&w.model),
        Arc::default(),
    );
    again.settle();
    let sent = again.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    let told = "`tide` with {\"day\":\"Sunday\"}";
    assert!(sent[0].contains(told), "{}", sent[0]);
    assert!(
        sent[0].contains("it was cut off, most likely by a restart"),
        "{}",
        sent[0]
    );
    assert!(sent[0].contains("make the same call again"), "{}", sent[0]);
    assert!(again.looks().is_empty());
}
