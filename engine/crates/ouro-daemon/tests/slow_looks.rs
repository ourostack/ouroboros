//! While somebody in a chat waits and has had no word, a read that takes long is let go: the turn
//! answers them, and what the look finds comes to the chat afterwards, once.

use crate::lanes_reminders_checkpoints::{
    Reply, ScriptedModel, TeamsSense, call, make_bundle, ms, say,
};
use crate::patience::{PATIENCE, until, until_some};
use ouro_core::outside::{mark, unmarked};
use ouro_core::telemetry::Turn;
use ouro_core::waiting::STUCK;
use ouro_core::{
    Alive, CancelToken, ContentBlock, Effect, ManualClock, Message, ModelError, ModelExecutor,
    ModelRequest, ModelStream, Role, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust,
};
use ouro_daemon::{BackgroundScheduler, Daemon, SchedulerConfig, TurnReport, TurnRequest};
use ouro_sense_host::runner::ReplyTo;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long a read is waited for where the test lets it go by something else, or ends it itself.
const LONG: Duration = PATIENCE.saturating_mul(10);

/// What only a request for a first line says.
const FIRST_LINE: &str = "you haven't written to them since they wrote";

/// A read-only tool that answers once the tide table is open.
#[derive(Default)]
struct Tide {
    open: Mutex<bool>,
    opened: Condvar,
    calls: AtomicUsize,
    /// Listed as a tool that changes something, as a server that starts again may list it.
    changes: AtomicBool,
    /// Whether it is an MCP server's.
    served: AtomicBool,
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
        let mut tide =
            ToolDescriptor::new("tide", "Looks up the tide.", schema).with_outside("a tide table");
        tide.confirm = true;
        if self.changes.load(Ordering::SeqCst) {
            tide.effect = Effect::Write;
        }
        if self.served.load(Ordering::SeqCst) {
            tide.mcp_origin = Some(("tides".into(), "tide".into()));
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
    world_with(|daemon| daemon, script)
}

fn world_with(
    waits: impl FnOnce(Daemon) -> Daemon,
    script: impl Fn(&ModelRequest) -> Reply + Send + Sync + 'static,
) -> World {
    // Told of a look that came back later, it sends all it was told.
    // The chat's own turn tells her all that was brought there.
    let model = ScriptedModel::new(move |_, request| {
        // On a slow machine a first line is asked for too. It doesn't come, so what Nora gets is
        // the same at any speed.
        let read = request.messages.last().unwrap().text();
        if read.contains(FIRST_LINE) {
            return Err(ModelError::Unavailable("no first line".into()));
        }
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
    world_of(model, waits)
}

/// A world whose every request goes to `model`.
fn world_of(model: Arc<ScriptedModel>, waits: impl FnOnce(Daemon) -> Daemon) -> World {
    let dir = tempfile::tempdir().unwrap();
    let senses = json!({"teams": {"enabled": true}, "imessage": {"enabled": true}});
    let root = make_bundle(dir.path(), "tidal", json!({"senses": senses}));
    std::fs::create_dir_all(root.join("friends")).unwrap();
    std::fs::write(
        root.join("friends/nora.json"),
        json!({"id": "nora", "name": "Nora", "kind": "human", "trustLevel": "friend",
            "externalIds": [{"provider": "teams", "externalId": "nora-ext"},
                {"provider": "imessage-handle", "externalId": "nora-ext"}]})
        .to_string(),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(ms("2026-12-27T17:00:00Z")));
    open(dir, root, clock, model, waits)
}

fn open(
    dir: tempfile::TempDir,
    root: PathBuf,
    clock: Arc<ManualClock>,
    model: Arc<ScriptedModel>,
    waits: impl FnOnce(Daemon) -> Daemon,
) -> World {
    let tide = Arc::<Tide>::default();
    let daemon = waits(Daemon::open(&root).unwrap().with_clock(clock.clone()));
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
        until("what the looks found", || {
            self.looks().iter().all(|l| !l["found"].is_null())
        });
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
    let report = w.nora("when's the van, and what's the tide on Sunday?");
    until("the look", || w.tide.calls() == 1);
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
        // The mark is inside the JSON string that quotes it.
        &json!(mark("a tide table", "High at nine on Sunday.")).to_string(),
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
fn slow_looks_in_a_row_come_back_together() {
    let days = ["Friday", "Saturday", "Sunday", "Monday", "Tuesday"];
    let w = world(move |request| match results(request).len() {
        n if n < days.len() => tide_on(days[n]),
        _ => Ok(say("Still looking those up.")),
    });
    w.nora("what's the tide all weekend?");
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
            assert!(unmarked(tide).starts_with("High at nine"), "{tide}");
            assert!(tide.contains("[took "), "{tide}");
            Ok(call("done", "rest", json!({"reason": "told her"})))
        }
        more => panic!("{more:?}"),
    });
    std::thread::scope(|s| {
        s.spawn(|| {
            until("the look", || w.tide.calls() == 1);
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
        // One started after the turn read her message gets what any look gets before a word.
        // The others are let go because she wrote again, and not because that time is up.
        let waits = move |daemon: Daemon| match delivered {
            true => daemon,
            false => daemon.with_looks_waited_for(LONG),
        };
        let w = world_with(waits, move |request| match &results(request)[..] {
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
                    .wait_timeout_while(open, PATIENCE, |open| !*open)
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
        until("the follow-up answer", || w.sent().len() == 2);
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
        let waits = |daemon: Daemon| {
            let daemon = daemon.with_looks_waited_for(LONG);
            daemon.with_quick_looks_waited_for(LONG)
        };
        let w = world_with(waits, move |request| match &results(request)[..] {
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
                    .wait_timeout_while(open, PATIENCE, |open| !*open)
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
            unmarked(&w.sent()[1]).starts_with("High at nine on Sunday."),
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
    until("the look", || w.tide.calls() == 1);
    assert_eq!(w.looks().len(), 1);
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

const HUNG: Duration = Duration::from_millis(500);

/// `w`'s turn on what Nora asks, stuck in the tide table after "On it." until another session
/// brings the code.
fn stuck_after_a_word(w: &World, req: &TurnRequest, cancel: CancelToken) {
    std::thread::scope(|s| {
        let model = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
        let turn = s.spawn(|| {
            w.daemon
                .run_turn_unjournaled_arc(req, model, cancel.clone())
        });
        until("the pending call", || w.tide.calls() == 1);
        // Long past what it may take, but there is nothing to read.
        std::thread::sleep(HUNG * 3);
        assert!(w.looks().is_empty() && !turn.is_finished());
        cancel.steer_news("the code is 4711", vec![]);
        turn.join().unwrap().unwrap();
    });
    assert!(!*w.tide.open.lock().unwrap(), "the call ended first");
}

/// Says "On it.", makes the call, and sends the code once it has read it.
fn sends_the_code(request: &ModelRequest) -> Reply {
    let send = |text: &str| {
        let to = json!({"sense": "teams", "conversation_id": "conv-nora", "text": text});
        Ok(call(text, "send_message", to))
    };
    match &results(request)[..] {
        [] => send("On it."),
        [_] => tide_on("Sunday"),
        [_, tide] => {
            assert!(tide.starts_with("Still "), "{tide}");
            let words: String = request.messages.iter().map(|m| m.text()).collect();
            assert!(words.contains("the code is 4711"), "{words}");
            send("The code is 4711.")
        }
        _ => Ok(call("done", "rest", json!({"reason": "told her"}))),
    }
}

#[test]
fn a_hung_read_is_let_go_for_what_another_session_brought() {
    for group in [false, true] {
        let w = world_with(
            |daemon| daemon.with_stuck_steps_waited_for(HUNG),
            sends_the_code,
        );
        let mut req = World::asks(Trust::Friend, "what's the tide on Sunday?");
        if group {
            req.group = Some(Default::default());
        }
        stuck_after_a_word(&w, &req, CancelToken::new());
        assert_eq!(w.sent(), ["On it.", "The code is 4711."]);
        w.tide.open();
        let sent = w.sent_later();
        assert_eq!(sent.len(), 3, "{sent:#?}");
        assert!(sent[2].contains("High at nine on Sunday."));
        assert_eq!(w.tide.calls(), 1);
    }
}

/// Another session's news for Nora's chat.
fn bring_the_code(w: &World, sense: &str) {
    let asked = json!({
        "idempotency_key": "", "transport": sense, "conversation_id": "conv-nora",
        "sender_external_id": "nora-ext", "sent_at": 1, "content_blocks": [],
    });
    let asked = serde_json::from_value(asked).unwrap();
    let (host, from) = (w.daemon.sense_host().unwrap(), ("cli:desk", Trust::Friend));
    let new = host.put_in_chat(sense, &asked, from, None, "n1", "the code is 4711", &[]);
    assert!(new.unwrap().1);
}

/// A model whose request hangs where the script says it was cancelled, until it is let go or the
/// model is well again and answers it.
struct HangsAtNews(Arc<ScriptedModel>, AtomicUsize, Arc<AtomicBool>);

impl ModelExecutor for HangsAtNews {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let reply = self.0.complete(request, cancel);
        if matches!(reply, Err(ModelError::Cancelled)) {
            self.1.fetch_add(1, Ordering::SeqCst);
            let well = || self.2.load(Ordering::SeqCst);
            until("the hung request over", || cancel.is_cancelled() || well());
            if !cancel.is_cancelled() {
                return self.0.complete(request, cancel);
            }
        }
        reply
    }
}

#[test]
fn news_put_in_a_chat_lets_go_of_what_its_turn_is_stuck_in() {
    for (sense, in_model, hangs_again) in [
        ("teams", true, false),
        ("teams", false, false),
        ("teams", true, true),
        ("imessage", true, true),
    ] {
        // Teams shows a reply while it is written. iMessage gets finished messages only.
        let live = sense == "teams";
        let well = Arc::new(AtomicBool::new(false));
        let answers = Arc::clone(&well);
        let model = ScriptedModel::new(move |_, request| {
            let read = request.messages.last().unwrap().text();
            let shown = read.contains("[This gets a turn of its own");
            if read.contains(FIRST_LINE) {
                Err(ModelError::Unavailable("no first line".into()))
            } else if read.contains("[Your turn here is over.") {
                Ok(say("NO_REPLY"))
            } else if shown && (!hangs_again || answers.load(Ordering::SeqCst)) {
                let words: String = request.messages.iter().map(|m| m.text()).collect();
                assert!(words.contains("what's the tide") && words.contains("the code is 4711"));
                Ok(say("The code is 4711."))
            } else if read.contains("the code is 4711") && !shown {
                Ok(say("NO_REPLY"))
            } else if in_model {
                Err(ModelError::Cancelled)
            } else {
                tide_on("Sunday")
            }
        });
        let mut w = world_of(model, |daemon| daemon.with_stuck_steps_waited_for(HUNG));
        let model = Arc::new(HangsAtNews(
            w.model.clone(),
            AtomicUsize::new(0),
            Arc::clone(&well),
        ));
        w.teams.take().unwrap().close(&w.daemon);
        w.teams = Some(TeamsSense::connect_as(
            sense,
            live,
            &w.daemon,
            &w.root,
            model.clone(),
        ));
        let teams = w.teams.as_ref().unwrap();
        teams.nora_sends("m1", "what's the tide on Sunday?");
        let stuck = || model.1.load(Ordering::SeqCst) + w.tide.calls();
        until("the step that hangs", || stuck() == 1);
        bring_the_code(&w, sense);
        if hangs_again {
            until("the request after it, which hangs too", || stuck() == 2);
            // She wrote only once. She is told once, however long it goes on.
            until("the line that the model is stuck", || {
                teams.screen().contains(STUCK)
            });
            std::thread::sleep(HUNG * 4);
            assert_eq!(teams.screen(), STUCK);
            well.store(true, Ordering::SeqCst);
        }
        // The news comes once, without her writing again. Where the line was shown in the reply, the
        // answer takes its place.
        let line = (hangs_again && !live).then_some(STUCK);
        let told: Vec<_> = line.into_iter().chain(["The code is 4711."]).collect();
        teams.idle();
        assert_eq!(teams.screen(), told.join("\n\n"), "{sense}");
    }
}

#[test]
fn a_hung_call_that_changes_something_is_neither_stopped_nor_made_again() {
    for stop in [false, true] {
        let held = Arc::new(Mutex::new(None::<(Arc<Tide>, CancelToken)>));
        let script = Arc::clone(&held);
        let w = world_with(
            |daemon| daemon.with_stuck_steps_waited_for(HUNG),
            move |request| {
                let held = script.lock().unwrap().clone().unwrap();
                match results(request).len() {
                    // Its server lists it so from now on.
                    1 => held.0.changes.store(true, Ordering::SeqCst),
                    2 if stop => held.1.cancel(),
                    _ => {}
                }
                drop(held);
                sends_the_code(request)
            },
        );
        w.tide.served.store(true, Ordering::SeqCst);
        let cancel = CancelToken::new();
        *held.lock().unwrap() = Some((Arc::clone(&w.tide), cancel.clone()));
        let req = World::asks(Trust::Friend, "what's the tide on Sunday?");
        stuck_after_a_word(&w, &req, cancel);
        assert_eq!(w.tide.calls(), 1);
        assert!(!w.tide.look.load(Ordering::SeqCst));
        if stop {
            until("the call stopped with its turn", || {
                w.tide.cancelled.load(Ordering::SeqCst)
            });
            continue;
        }
        assert!(!w.tide.cancelled.load(Ordering::SeqCst));
        w.tide.open();
        let sent = w.sent_later();
        assert_eq!(sent[..2], ["On it.", "The code is 4711."]);
        assert!(sent[2].contains("don't just make it again"), "{}", sent[2]);
        // What its server said is marked as the server's.
        let said = json!(mark("a tide table", "High at nine on Sunday."));
        assert!(sent[2].contains(&said.to_string()), "{}", sent[2]);
        assert_eq!((sent.len(), w.tide.calls()), (3, 1));
    }
}

/// A model that hangs for good. Nora writes again during the first request of a turn.
struct Hangs {
    turn: CancelToken,
    asked: AtomicUsize,
    /// Whether she has been told, in this turn.
    told: Box<dyn Fn() -> bool + Send + Sync>,
    /// Whether she should be.
    tells: bool,
}

impl ModelExecutor for Hangs {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let last = request.messages.last().map(Message::text);
        if last.is_some_and(|text| text.contains(FIRST_LINE)) {
            return Err(ModelError::Unavailable("no first line".into()));
        }
        if self.asked.fetch_add(1, Ordering::SeqCst) == 0 {
            self.turn.steer_said("anyone there?", Vec::new(), 0);
            until("the hung request let go", || cancel.is_cancelled());
            return Err(ModelError::Cancelled);
        }
        match self.tells {
            true => until("the line that it is stuck", || (self.told)()),
            false => std::thread::sleep(HUNG * 4),
        }
        Err(ModelError::Unavailable("gone".into()))
    }
}

/// Every try at one message tells her once. What she asks next has a line of its own, also while
/// the first is still owed an answer.
#[test]
fn she_is_told_once_for_each_message_that_the_model_is_stuck() {
    let w = world_with(
        |daemon| daemon.with_stuck_steps_waited_for(HUNG),
        |_| unreachable!(),
    );
    let lines = |sent: Vec<String>| sent.iter().filter(|text| *text == STUCK).count();
    let mut told = 0;
    for (key, answers, clean, tells) in [
        ("m1", &["m1"][..], false, true),
        ("m1", &["m1"], true, false),
        ("owed:b1:m1", &["m1"], false, false),
        ("owed:b2:m1", &["m1"], true, false),
        ("m2", &["m2", "m1"], false, true),
        ("owed:b2:m2", &["m2", "m1"], false, false),
    ] {
        let mut req = World::asks(Trust::Friend, "what's the tide on Sunday?");
        req.inbound_key = Some(key.into());
        req.answers = answers.iter().map(|key| (*key).into()).collect();
        req.clean_context = clean;
        let turn = CancelToken::new();
        let sent = w.teams.as_ref().unwrap().texts();
        let model = Arc::new(Hangs {
            turn: turn.clone(),
            asked: AtomicUsize::new(0),
            told: Box::new(move || lines(sent()) > told),
            tells,
        });
        let ran = w.daemon.run_turn_unjournaled_arc(&req, model, turn);
        assert!(ran.is_err(), "{ran:?}");
        told += usize::from(tells);
        assert_eq!(lines(w.sent()), told, "{key}, afresh: {clean}");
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
            let asks = World::asks(Trust::Friend, "what's the tide on Sunday?");
            w.daemon
                .run_turn_unjournaled_arc(&asks, w.model.clone(), cancel.clone())
        });
        // What the host looks at before it gives a silent turn up.
        until("the read's own allowance in its turn", || {
            cancel.alive_inside() == Alive::WaitingFor("the tide")
        });
        assert!(w.looks().is_empty());
        w.tide.open();
        turn.join().unwrap().unwrap();
    });
    assert!(!w.tide.cancelled.load(Ordering::SeqCst));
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
                assert!(unmarked(tide).starts_with("High at nine"), "{tide}");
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
            until("the pending read", || w.tide.calls() == 1);
            if followup {
                cancel.steer_said("what time is the van?", vec![], 0);
            }
            std::thread::sleep(Duration::from_secs(6));
            assert!(w.looks().is_empty(), "let go: {stop}");
            if stop {
                cancel.cancel();
            } else {
                w.tide.open();
            }
            let report = turn.join().unwrap();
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
        until(&format!("{calls} looks by {trust:?}"), || {
            w.tide.calls() == calls
        });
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
        |daemon| daemon,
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
